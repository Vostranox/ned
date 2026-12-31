// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Git list decorations leave the text intact for navigation and copying. Restyle the
//! heading in place because a concealed heading would still occupy a row.
//! Section headings and file status icons follow Zed's Git panel.

use std::ops::Range;
use std::sync::Arc;

use ned_base::{BufferId, FaceId, Pos};
use ned_core::face::{ColorRef, FaceSpec, Weight, register_pill};
use ned_core::prompt::annotation::cells;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::section::SectionState;
use ned_core::section::visibility::HeadingMarks;
use ned_core::value::Value;
use ned_core::{CmdError, Cx, Editor};
use ned_git::diff_model::DiffModel;
use ned_git::parse::diff::{FileDiff, FileStatus};
use ned_text::{
    CursorRel, DecorKind, DecorScope, Decoration, EolStyle, Gravity, Side, StyledText, Text, VRow,
};

use crate::log_look::LookFaces;
use crate::refs_look::{self, RowFaces};
use crate::{diff_buffer, diff_look, refs, revision_look, status};

ned_core::declare_options! {
    /// Whether the status and revision buffers draw a
    /// list's line counts in one column: two cells after its widest row, `+N` and `−M` right-aligned in
    /// sub-columns of their own, a zero part left out, a row too wide for the window cut with `…` before
    /// them. Off, each row's `+N −M` follows its name.
    pub STAT_COLUMN: bool = "git.stat_column", default true, scopes GLOBAL, example false,
        apply column_changed;
}

/// Keep bands separate from the diff decorations that an edited hunk replaces.
pub(crate) const NAMESPACE: &str = "git-status-look";

const HEADERS: &str = "headers";

const ERROR: &str = "error";

const UNTRACKED: &str = "untracked";

const STASH: &str = "stash";

/// These headings keep their fringe marks.
const PLAIN: [&str; 3] = [HEADERS, ERROR, STASH];

/// Process headings keep their command, argument and exit code colours.
const UNTITLED: [&str; 1] = ["process"];

const LOOK_MODES: [&str; 7] = [
    status::STATUS_MODE,
    crate::staging::STAGING_MODE,
    crate::stash::STASH_MODE,
    crate::stash::STASHES_MODE,
    refs::REFS_MODE,
    crate::cherry::CHERRY_MODE,
    crate::process_buffer::PROCESS_MODE,
];

#[derive(Clone, Copy, Debug)]
pub(crate) struct StatusFaces {
    pub(crate) band: FaceId,
    title: FaceId,
    count: FaceId,
    chevron: FaceId,
    pub(crate) label: FaceId,
    upstream: FaceId,
    directory: FaceId,
    modified: FaceId,
    added: FaceId,
    deleted: FaceId,
    renamed: FaceId,
    unmerged: FaceId,
    untracked: FaceId,
}

impl StatusFaces {
    fn register(reg: &mut Registrar<'_>) -> StatusFaces {
        let palette = |name: &str| Some(ColorRef::Palette(Arc::from(name)));
        let fg = |colour: &str| FaceSpec {
            fg: palette(colour),
            ..FaceSpec::default()
        };
        StatusFaces {
            band: reg.face(
                "git-section-band",
                FaceSpec {
                    bg: palette("bg0-5"),
                    ..FaceSpec::default()
                },
            ),
            title: reg.face(
                "git-section-title",
                FaceSpec {
                    weight: Some(Weight(700)),
                    ..fg("quartz1")
                },
            ),
            count: register_pill(reg, "git-section-count", "quartz1", "bg1", false),
            chevron: reg.face("git-section-chevron", fg("quartz1")),
            label: reg.face("git-header-label", fg("quartz1")),
            upstream: reg.face("git-ref-upstream", fg("quartz1")),
            directory: reg.face("git-file-directory", fg("quartz1")),
            modified: reg.face("git-file-modified", fg("yellow")),
            added: reg.face("git-file-added", fg("green")),
            deleted: reg.face("git-file-deleted", fg("red")),
            renamed: reg.face("git-file-renamed", fg("niagara2")),
            unmerged: reg.face("git-file-unmerged", fg("yellow")),
            untracked: reg.face("git-file-untracked", fg("green")),
        }
    }

    /// ▾ and ▸ are 4×5 px at scale 1.
    fn marks(&self) -> HeadingMarks {
        HeadingMarks {
            open: StyledText::plain("▼ ", Some(self.chevron)),
            folded: StyledText::plain("▶ ", Some(self.chevron)),
            plain: PLAIN.iter().map(|&ty| Arc::from(ty)).collect(),
        }
    }

    /// JetBrains Mono draws ⊞ as ⊠.
    fn icon(&self, status: FileStatus) -> (&'static str, FaceId) {
        match status {
            FileStatus::Modified => ("⊙", self.modified),
            FileStatus::New | FileStatus::Copied => ("⊕", self.added),
            FileStatus::Deleted => ("⊖", self.deleted),
            FileStatus::Renamed => ("→", self.renamed),
            FileStatus::Unmerged => ("⚠", self.unmerged),
        }
    }

    /// An untracked row is just a path unless a stash diff supplies its status.
    pub(crate) fn file_row(&self, text: &Text, line: u32, untracked: bool, decos: &mut Vec<Decoration>) {
        let range = text.line_range(line);
        let content = text.slice(range.clone()).to_cow();
        let path_start = if let Some(status) = status::heading_status(&content) {
            let (icon, face) = self.icon(status);
            decos.push(conceal(
                range.start..range.start + status::STATUS_WIDTH,
                StyledText::plain(&format!("{icon} "), Some(face)),
            ));
            status::STATUS_WIDTH
        } else if untracked {
            let icon = StyledText::plain("⊕ ", Some(self.untracked));
            decos.push(decoration(
                range.start..range.start,
                DecorKind::Inline {
                    text: icon,
                    side: Side::Before,
                    cursor: CursorRel::AfterText,
                },
                0,
            ));
            0
        } else {
            return;
        };
        let at = range.start + path_start;
        for dir in directories(&content[path_start..]) {
            decos.push(diff_look::highlight(
                at + dir.start..at + dir.end,
                self.directory,
                10,
            ));
        }
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    let faces = StatusFaces::register(reg);
    reg.extension(faces);
    ned_core::decor::namespace(reg.editor(), NAMESPACE);
    Ok(())
}

pub(crate) fn draws(ed: &Editor, b: BufferId) -> bool {
    LOOK_MODES.iter().any(|&mode| is_mode(ed, b, mode))
}

fn is_mode(ed: &Editor, b: BufferId, mode: &str) -> bool {
    let mode = ed.reg.modes.id(mode);
    ed.buffers.get(b).is_some_and(|buffer| Some(buffer.major) == mode)
}

pub(crate) fn diff_file_rows(ed: &Editor, b: BufferId) -> Option<StatusFaces> {
    if !is_mode(ed, b, diff_buffer::DIFF_MODE) {
        return None;
    }
    ed.ext.get::<StatusFaces>().copied()
}

/// Install the heading marks before the first render to avoid showing fringe marks first.
pub(crate) fn prepare(ed: &mut Editor, b: BufferId) {
    let marks = ed
        .ext
        .get::<StatusFaces>()
        .filter(|_| draws(ed, b))
        .map(|faces| Arc::new(faces.marks()));
    if let (Some(marks), Some(buffer)) = (marks, ed.buffers.get_mut(b)) {
        buffer.ext.insert(marks);
    }
}

fn column_changed(cx: &mut Cx<'_>, _args: &[Value]) -> Result<Value, CmdError> {
    let ed = cx.editor();
    let drawn: Vec<BufferId> = ed
        .buffers
        .iter()
        .map(|(b, _)| b)
        .filter(|&b| draws(ed, b))
        .collect();
    diff_look::invalidate(ed);
    for b in drawn {
        diff_look::redraw(cx, b);
    }
    revision_look::redraw_all(cx);
    Ok(Value::Nil)
}

const GAP: usize = 2;

/// Measure the whole list so folding a file leaves the column in place.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) struct StatColumn {
    longest: usize,
    plus: usize,
    minus: usize,
}

impl StatColumn {
    pub(crate) fn of(model: &DiffModel) -> StatColumn {
        StatColumn::of_files(model.files().iter().map(|file| (file.diff(), file.stat())))
    }

    pub(crate) fn of_files<'a>(files: impl IntoIterator<Item = (&'a FileDiff, (u32, u32))>) -> StatColumn {
        files
            .into_iter()
            .fold(StatColumn::default(), |column, (file, (added, removed))| {
                StatColumn {
                    longest: column.longest.max(row_cells(&status::file_heading(file))),
                    plus: column.plus.max(part_cells(added)),
                    minus: column.minus.max(part_cells(removed)),
                }
            })
    }

    fn width(&self) -> usize {
        self.plus + self.minus + usize::from(self.plus > 0 && self.minus > 0)
    }

    /// `cols` is zero when the window width is unknown.
    fn at(&self, cols: usize) -> usize {
        let at = self.longest + GAP;
        match cols {
            0 => at,
            cols => at.min(cols.saturating_sub(self.width())),
        }
    }

    fn counts(&self, added: u32, removed: u32, (plus, minus): (FaceId, FaceId)) -> StyledText {
        let part = |n: u32, sign: &str| {
            if n == 0 {
                String::new()
            } else {
                format!("{sign}{n}")
            }
        };
        let (added, removed) = (part(added, "+"), part(removed, "\u{2212}"));
        let mut text = format!("{added:>width$}", width = self.plus);
        let split = text.len();
        if !removed.is_empty() {
            let space = usize::from(self.plus > 0);
            text.push_str(&format!("{:space$}{removed:>width$}", "", width = self.minus));
        }
        let at = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
        let plus_from = at(split - added.len());
        let minus_from = at(text.len() - removed.len());
        StyledText {
            faces: Arc::from([(plus_from..at(split), plus), (minus_from..at(text.len()), minus)]),
            text: Arc::from(text),
        }
    }

    pub(crate) fn draw(
        &self,
        text: &Text,
        line: u32,
        (added, removed): (u32, u32),
        faces: (FaceId, FaceId),
        cols: usize,
        decos: &mut Vec<Decoration>,
    ) {
        let range = text.line_range(line);
        let content = text.slice(range.clone()).to_cow();
        let at = self.at(cols);
        let mut shown = row_cells(&content);
        // The cut keeps a cell of the name and the `…`.
        if shown + GAP > at
            && let Some(keep) = at.checked_sub(GAP + 1).filter(|&keep| keep > NAME_START)
            && let Some((cut, kept)) = cut(&content, keep)
        {
            decos.push(conceal(
                range.start + cut..range.end,
                StyledText::plain("…", None),
            ));
            shown = kept + 1;
        }
        let gap = u16::try_from(at.saturating_sub(shown).max(GAP)).unwrap_or(u16::MAX);
        decos.push(decoration(
            range.end..range.end,
            DecorKind::Eol {
                text: self.counts(added, removed, faces),
                style: EolStyle::Trailing { gap },
            },
            0,
        ));
    }
}

fn part_cells(n: u32) -> usize {
    if n == 0 { 0 } else { 1 + n.to_string().len() }
}

/// Where a file row's name starts in the look: after its icon and a space.
const NAME_START: usize = 2;

pub(crate) fn row_cells(heading: &str) -> usize {
    match heading.get(status::STATUS_WIDTH..) {
        Some(name) if status::heading_status(heading).is_some() => NAME_START + cells(name),
        _ => cells(heading),
    }
}

/// Returns the byte offset of the cut and the number of cells before it.
fn cut(heading: &str, keep: usize) -> Option<(usize, usize)> {
    let (start, mut shown) = match status::heading_status(heading) {
        Some(_) => (status::STATUS_WIDTH, NAME_START),
        None => (0, 0),
    };
    for (i, c) in heading.get(start..)?.char_indices() {
        let width = cells(c.encode_utf8(&mut [0; 4]));
        if shown + width > keep {
            return Some((start + i, shown));
        }
        shown += width;
    }
    None
}

#[derive(Debug)]
struct Top {
    ty: Arc<str>,
    range: Range<Pos>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Row {
    Header { titled: bool },
    Body { in_headers: bool },
}

#[derive(Debug)]
pub(crate) struct Pass {
    faces: StatusFaces,
    tops: Vec<Top>,
    label_width: usize,
    refs: Option<(Arc<refs::Rows>, RowFaces)>,
    /// The lines banded so far, in order: their text without the line break.
    banded: Vec<Range<Pos>>,
    tints: Vec<(Range<Pos>, FaceId)>,
    decos: Vec<Decoration>,
}

impl Pass {
    pub(crate) fn of(ed: &Editor, b: BufferId) -> Option<Pass> {
        if !draws(ed, b) {
            return None;
        }
        let faces = ed.ext.get::<StatusFaces>().copied()?;
        let buffer = ed.buffers.get(b)?;
        let state = buffer.ext.get::<SectionState>()?;
        let table = state.table();
        let tops: Vec<Top> = table
            .get(0)?
            .children
            .iter()
            .filter_map(|&n| {
                let range = buffer.items.range(state.item_of(n)?)?;
                Some(Top {
                    ty: Arc::clone(&table.get(n)?.ty),
                    range,
                })
            })
            .collect();
        let text = buffer.text();
        let label_width = tops
            .iter()
            .filter(|top| &*top.ty == HEADERS)
            .flat_map(|top| text.line_of(top.range.start)..text.line_of(top.range.end))
            .filter_map(|line| {
                let content = text.slice(text.line_range(line)).to_cow();
                status::header_label(&content).map(str::len)
            })
            .max()
            .map_or(0, |longest| longest + 1);
        let refs = refs::rows_of(ed, b)
            .zip(ed.ext.get::<LookFaces>())
            .map(|(rows, &pills)| {
                let faces = RowFaces {
                    pills,
                    upstream: faces.upstream,
                };
                (rows, faces)
            });
        Some(Pass {
            faces,
            tops,
            label_width,
            refs,
            banded: Vec::new(),
            tints: crate::selection::tints(ed, b),
            decos: Vec::new(),
        })
    }

    fn top_at(&self, pos: Pos) -> Option<&Top> {
        let i = self.tops.partition_point(|top| top.range.end <= pos);
        self.tops.get(i).filter(|top| top.range.start <= pos)
    }

    fn row(&self, text: &Text, line: u32) -> Option<(Row, Range<Pos>)> {
        let range = text.line_range(line);
        let top = self.top_at(range.start)?;
        if range.is_empty() || &*top.ty == ERROR {
            return None;
        }
        let row = if !PLAIN.contains(&&*top.ty) && range.start == top.range.start {
            Row::Header {
                titled: !UNTITLED.contains(&&*top.ty),
            }
        } else {
            Row::Body {
                in_headers: &*top.ty == HEADERS,
            }
        };
        Some((row, range))
    }

    /// Visit lines in order so `banded` stays sorted.
    pub(crate) fn line(&mut self, text: &Text, line: u32) {
        let Some((row, range)) = self.row(text, line) else {
            return;
        };
        let content = text.slice(range.clone()).to_cow();
        match row {
            Row::Header { titled: true } => self.header(range.start, &content),
            Row::Header { titled: false } => {}
            Row::Body { in_headers } => {
                self.decos.push(decoration(
                    range.clone(),
                    DecorKind::LineBand {
                        face: self.faces.band,
                    },
                    BAND_PRIORITY,
                ));
                self.banded.push(range.clone());
                if in_headers && let Some(name) = status::header_label(&content) {
                    let label = format!("{name:<width$}", width = self.label_width);
                    self.decos.push(conceal(
                        range.start..range.start + status::LABEL_WIDTH,
                        StyledText::plain(&label, Some(self.faces.label)),
                    ));
                }
            }
        }
    }

    /// Keep the chip as wide as the text it conceals.
    fn header(&mut self, start: Pos, content: &str) {
        let (title, count) = split_count(content);
        self.decos.push(diff_look::highlight(
            start..start + title.len(),
            self.faces.title,
            10,
        ));
        if let Some(count) = count {
            let chip = format!("  {count} ");
            let len = u32::try_from(chip.len()).unwrap_or(u32::MAX);
            let styled = StyledText {
                text: Arc::from(chip.as_str()),
                faces: Arc::from([(1..len, self.faces.count)]),
            };
            self.decos
                .push(conceal(start + title.len()..start + content.len(), styled));
        }
    }

    pub(crate) fn file_row(&mut self, text: &Text, line: u32) {
        let start = text.line_range(line).start;
        let untracked = self.top_at(start).is_some_and(|top| &*top.ty == UNTRACKED);
        self.faces.file_row(text, line, untracked, &mut self.decos);
    }

    pub(crate) fn commit_row(&mut self, text: &Text, line: u32, value: &str) {
        let Some((rows, faces)) = &self.refs else {
            return;
        };
        if let Some(parts) = rows.get(value) {
            let range = text.line_range(line);
            refs_look::row(parts, range.start, range.len(), *faces, &mut self.decos);
        }
    }

    pub(crate) fn finish(mut self, look: &mut [Decoration]) -> Vec<Decoration> {
        let mut decos = std::mem::take(&mut self.decos);
        self.underlay(look);
        self.underlay(&mut decos);
        decos
    }

    fn underlay(&self, decos: &mut [Decoration]) {
        underlay_band(&self.banded, self.faces.band, &self.tints, decos);
    }
}

/// Line faces leave holes under virtual text. Include trailing gaps in the text so
/// they inherit the band too. Both `banded` and `tints` must be in line order.
pub(crate) fn underlay_band(
    banded: &[Range<Pos>],
    band: FaceId,
    tints: &[(Range<Pos>, FaceId)],
    decos: &mut [Decoration],
) {
    for deco in decos {
        let at = deco.range.start;
        let i = banded.partition_point(|line| line.end < at);
        if !banded.get(i).is_some_and(|line| line.start <= at) {
            continue;
        }
        let tint = tints.partition_point(|(line, _)| line.end < at);
        let band = tints
            .get(tint)
            .filter(|(line, _)| line.start <= at)
            .map_or(band, |&(_, face)| face);
        match &mut deco.kind {
            DecorKind::Inline { text, .. }
            | DecorKind::Conceal {
                replacement: Some(text),
            } => *text = on_band(text, 0, band),
            DecorKind::Eol { text, style } => {
                let gap = match style {
                    EolStyle::Trailing { gap } | EolStyle::Yielding { gap } => std::mem::take(gap),
                    EolStyle::RightAligned { .. } | EolStyle::Tag { .. } => 0,
                };
                *text = on_band(text, gap, band);
            }
            DecorKind::VirtualLines { rows, .. } if rows.iter().any(|row| row.face.is_none()) => {
                *rows = rows
                    .iter()
                    .map(|row| VRow {
                        face: row.face.or(Some(band)),
                        ..row.clone()
                    })
                    .collect();
            }
            _ => {}
        }
    }
}

/// Edited hunks render separately, outside [`Pass::finish`].
pub(crate) fn underlay(ed: &Editor, b: BufferId, decos: &mut [Decoration]) {
    let (Some(mut pass), Some(buffer)) = (Pass::of(ed, b), ed.buffers.get(b)) else {
        return;
    };
    let text = buffer.text();
    let starts = decos.iter().map(|deco| deco.range.start);
    let (Some(first), Some(last)) = (starts.clone().min(), starts.max()) else {
        return;
    };
    for line in text.line_of(first)..=text.line_of(last) {
        if let Some((Row::Body { .. }, range)) = pass.row(text, line) {
            pass.banded.push(range);
        }
    }
    pass.underlay(decos);
}

pub(crate) fn on_band(text: &StyledText, lead: u16, band: FaceId) -> StyledText {
    let shift = u32::from(lead);
    let all = format!("{}{}", " ".repeat(usize::from(lead)), text.text);
    let len = u32::try_from(all.len()).unwrap_or(u32::MAX);
    // A face listed later lies under the earlier ones.
    let faces = text
        .faces
        .iter()
        .map(|(range, face)| (range.start + shift..range.end + shift, *face))
        .chain([(0..len, band)])
        .collect();
    StyledText {
        text: Arc::from(all),
        faces,
    }
}

/// The priority of the bands: under every other line face (a diff's tints).
pub(crate) const BAND_PRIORITY: i32 = -10;

fn split_count(content: &str) -> (&str, Option<&str>) {
    let counted = content.strip_suffix(')').and_then(|rest| {
        let (title, count) = rest.rsplit_once(" (")?;
        let digits = count.strip_suffix('+').unwrap_or(count);
        (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())).then_some((title, count))
    });
    match counted {
        Some((title, count)) => (title, Some(count)),
        None => (content, None),
    }
}

/// A directory row's trailing slash belongs to its name.
fn directories(name: &str) -> Vec<Range<usize>> {
    let name = name.strip_suffix(" (binary)").unwrap_or(name);
    let mut dirs = Vec::new();
    let mut offset = 0;
    for path in name.split(" -> ") {
        if let Some(slash) = path.trim_end_matches('/').rfind('/') {
            dirs.push(offset..offset + slash + 1);
        }
        offset += path.len() + " -> ".len();
    }
    dirs
}

pub(crate) fn decoration(range: Range<Pos>, kind: DecorKind, priority: i32) -> Decoration {
    Decoration {
        range,
        kind,
        priority,
        scope: DecorScope::Buffer,
        gravity: (Gravity::Right, Gravity::Left),
        evaporate: false,
        data: None,
    }
}

pub(crate) fn conceal(range: Range<Pos>, replacement: StyledText) -> Decoration {
    Decoration {
        evaporate: true,
        ..decoration(
            range,
            DecorKind::Conceal {
                replacement: Some(replacement),
            },
            0,
        )
    }
}
