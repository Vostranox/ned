// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Table decorations leave the underlying text intact for marks, editing and copying.
//! Row and group header proportions follow Zed's tab switcher and list headers.

use std::ops::Range;
use std::sync::Arc;

use ned_base::{BufferId, FaceId, Pos, ViewId};
use ned_text::{
    CursorRel, DecorKind, DecorScope, Decoration, EolStyle, FringeBitmap, FringeItem, FringeSide, Gravity,
    Placement, Side, StyledText, VRow, VcsKind,
};

use crate::command::def::CmdError;
use crate::cx::Cx;
use crate::decor::lines::{LineLook, LineLookSlot, LineSight};
use crate::editor::Editor;
use crate::face::{ColorRef, FaceSpec, Weight, palette_face};
use crate::option::opt;
use crate::registry::{RegisterError, Registrar};
use crate::value::Value;

use crate::decor::icon::Icon;

crate::declare_options! {
    /// Whether a table's rows (the buffer list's, an exported pins list's) have their kind's icon before
    /// their title.
    pub TABLE_ICONS: bool = "list.table_icons", default true, scopes GLOBAL | MODE | BUFFER,
        example false, apply look_changed;
    /// Whether a table's rows come by group, a header above each group's first row, the group's title and
    /// its rows counted; `false` keeps the buffers' order (on the list's next `g`).
    pub TABLE_GROUPS: bool = "list.table_groups", default true, scopes GLOBAL | MODE | BUFFER,
        example false, apply look_changed;
    /// Whether a table's rows show their size at the right edge, before the mode.
    pub TABLE_SIZE: bool = "list.table_size", default true, scopes GLOBAL | MODE | BUFFER, example false,
        apply look_changed;
}

pub const MODIFIED: Icon = Icon::new("modified", "\u{25cf}", "*");
pub const READ_ONLY: Icon = Icon::new("read-only", "\u{f023}", "%");

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MarkTint {
    /// Mark for an action such as saving.
    Marked,
    /// Flag for deletion.
    Flagged,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct GroupHeader {
    pub title: Arc<str>,
    pub rows: usize,
    pub after_another: bool,
}

/// Byte ranges are relative to the original row. Edits can shorten it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct TableRow {
    pub icon: Option<Icon>,
    /// The bytes before the title that hide behind one cell of padding (a buffer list's mark columns).
    pub lead: Range<usize>,
    pub title: Range<usize>,
    pub detail: Option<Arc<str>>,
    /// With a face, truncate the detail to leave room for right-aligned text.
    pub doc_face: Option<FaceId>,
    /// The buffer the list was opened from.
    pub current: bool,
    pub modified: bool,
    pub read_only: bool,
    pub size: Option<Arc<str>>,
    pub columns: Option<Arc<str>>,
    /// Byte offset and character to check in the current text for each tint.
    pub marks: &'static [(usize, char, MarkTint)],
    pub group: Option<GroupHeader>,
}

#[derive(Clone, Copy, Debug)]
struct Faces {
    icon: FaceId,
    detail: FaceId,
    column: FaceId,
    current: FaceId,
    modified: FaceId,
    read_only: FaceId,
    group_title: FaceId,
    group_count: FaceId,
    /// The tint of a line and its fringe bar: marked, flagged.
    marks: [(FaceId, FaceId); 2],
}

#[derive(Debug)]
struct TableLook {
    faces: Faces,
    icons: bool,
    groups: bool,
    size: bool,
}

#[derive(Clone, Copy, Debug)]
struct Table;

/// The tints draw under other highlights.
const TINT_PRIORITY: i32 = -20;

fn decoration(range: Range<Pos>, kind: DecorKind, priority: i32) -> Decoration {
    Decoration {
        range,
        kind,
        priority,
        scope: DecorScope::Buffer,
        gravity: (Gravity::Left, Gravity::Right),
        evaporate: false,
        data: None,
    }
}

fn offset(at: usize) -> u32 {
    u32::try_from(at).unwrap_or(u32::MAX)
}

fn styled(pieces: &[(&str, Option<FaceId>)]) -> StyledText {
    let mut text = String::new();
    let mut faces = Vec::new();
    for (piece, face) in pieces {
        let from = offset(text.len());
        text.push_str(piece);
        if let Some(face) = face {
            faces.push((from..offset(text.len()), *face));
        }
    }
    StyledText {
        text: Arc::from(text),
        faces: Arc::from(faces),
    }
}

impl LineLook for TableLook {
    fn epoch(&self) -> u64 {
        u64::from(self.icons) | u64::from(self.groups) << 1 | u64::from(self.size) << 2
    }

    fn line(&self, sight: &LineSight<'_>, line: u32, f: &mut dyn FnMut(Decoration)) {
        let range = sight.text.line_range(line);
        let Some(row) = sight
            .items
            .starting_in(range.clone())
            .and_then(|(_, payload)| payload.downcast_ref::<TableRow>())
        else {
            return;
        };
        let shown = sight.text.slice(range.clone()).to_cow();
        self.row(row, &shown, &range, f);
    }
}

impl TableLook {
    fn row(&self, row: &TableRow, shown: &str, range: &Range<Pos>, f: &mut dyn FnMut(Decoration)) {
        let faces = &self.faces;
        let len = shown.len();
        let at = |r: &Range<usize>| range.start + r.start.min(len)..range.start + r.end.min(len);
        let header = row.group.as_ref().filter(|_| self.groups);
        if let Some(group) = header {
            f(decoration(
                range.start..range.start,
                DecorKind::VirtualLines {
                    placement: Placement::Above,
                    rows: self.header(group).into(),
                    wrap: false,
                    embed: None,
                },
                0,
            ));
        }
        if let Some(&(_, _, kind)) = row
            .marks
            .iter()
            .find(|&&(column, mark, _)| shown.get(column..).is_some_and(|s| s.starts_with(mark)))
        {
            let (tint, bar) = faces.marks[usize::from(kind == MarkTint::Flagged)];
            // A band would also tint the header's virtual rows.
            let across = if header.is_some() {
                DecorKind::LineFace { face: tint }
            } else {
                DecorKind::LineBand { face: tint }
            };
            f(decoration(range.clone(), across, TINT_PRIORITY));
            f(decoration(
                range.clone(),
                DecorKind::Highlight { face: tint },
                TINT_PRIORITY,
            ));
            let item = FringeItem {
                bitmap: FringeBitmap::Vcs(VcsKind::Changed),
                face: bar,
                priority: 10,
            };
            f(decoration(
                range.start..range.start,
                DecorKind::Fringe {
                    side: FringeSide::Left,
                    item,
                },
                0,
            ));
        }
        if !row.lead.is_empty() {
            f(decoration(
                at(&row.lead),
                DecorKind::Conceal {
                    replacement: Some(StyledText::plain(" ", None)),
                },
                0,
            ));
        }
        let title = at(&row.title);
        if self.icons
            && let Some(icon) = row.icon
        {
            let glyph = format!("{} ", icon.glyph);
            f(decoration(
                title.start..title.start,
                DecorKind::Inline {
                    text: styled(&[(&glyph, Some(faces.icon))]),
                    side: Side::Before,
                    cursor: CursorRel::AfterText,
                },
                0,
            ));
        }
        if row.current && !title.is_empty() {
            f(decoration(
                title.clone(),
                DecorKind::Highlight { face: faces.current },
                0,
            ));
        }
        let doc = row.doc_face.and_then(|face| Some((row.detail.as_deref()?, face)));
        let detail = row
            .detail
            .as_deref()
            .filter(|_| doc.is_none())
            .map(|detail| styled(&[("  ", None), (detail, Some(faces.detail))]));
        let tail = title.end..range.end;
        if !tail.is_empty() {
            f(decoration(tail, DecorKind::Conceal { replacement: detail }, 0));
        } else if let Some(text) = detail {
            f(decoration(
                range.end..range.end,
                DecorKind::Inline {
                    text,
                    side: Side::Before,
                    cursor: CursorRel::AfterText,
                },
                0,
            ));
        }
        if let Some((doc, face)) = doc {
            f(decoration(
                range.end..range.end,
                DecorKind::Eol {
                    text: styled(&[(doc, Some(face))]),
                    style: EolStyle::Yielding { gap: 2 },
                },
                -1,
            ));
        }
        f(decoration(
            range.end..range.end,
            DecorKind::Eol {
                text: self.end(row),
                style: EolStyle::RightAligned {
                    reserved: 1,
                    min_room: 8,
                },
            },
            0,
        ));
    }

    fn header(&self, group: &GroupHeader) -> Vec<VRow> {
        let row = |text: StyledText| VRow {
            indent: 1,
            text,
            face: None,
            extend: false,
        };
        let count = group.rows.to_string();
        let title = styled(&[
            (&group.title, Some(self.faces.group_title)),
            (" ", None),
            (&count, Some(self.faces.group_count)),
        ]);
        let mut rows = Vec::with_capacity(2);
        if group.after_another {
            rows.push(row(StyledText::plain("", None)));
        }
        rows.push(row(title));
        rows
    }

    /// Dim the gaps too. A truncation ellipsis inherits the last visible character's face.
    fn end(&self, row: &TableRow) -> StyledText {
        let faces = &self.faces;
        let slot = |on: bool, icon: Icon, face: FaceId| {
            (
                if on {
                    icon.glyph.to_string()
                } else {
                    " ".to_owned()
                },
                on.then_some(face),
            )
        };
        let (dot, dot_face) = slot(row.modified, MODIFIED, faces.modified);
        let (lock, lock_face) = slot(row.read_only, READ_ONLY, faces.read_only);
        let size = row.size.as_deref().filter(|_| self.size);
        let columns = row.columns.as_deref().unwrap_or_default();
        styled(&[
            (&dot, dot_face),
            (" ", None),
            (&lock, lock_face),
            ("  ", Some(faces.column)),
            (size.unwrap_or_default(), Some(faces.column)),
            (if size.is_some() { "  " } else { "" }, Some(faces.column)),
            (columns, Some(faces.column)),
        ])
    }
}

/// Call after writing the rows.
pub fn show(ed: &mut Editor, buf: BufferId) {
    let Some(b) = ed.buffers.get_mut(buf) else {
        return;
    };
    b.ext.insert(Table);
    refresh(ed, buf);
}

pub fn hide(ed: &mut Editor, buf: BufferId) {
    if let Some(b) = ed.buffers.get_mut(buf)
        && b.ext.get::<Table>().is_some()
    {
        b.ext.remove::<Table>();
        b.ext.remove::<LineLookSlot>();
    }
}

pub fn grouped(ed: &Editor, buf: BufferId) -> bool {
    opt(ed, TABLE_GROUPS, buf, ViewId::default())
}

pub fn extra_rows(ed: &Editor, buf: BufferId) -> u32 {
    let Some(b) = ed.buffers.get(buf).filter(|b| b.ext.get::<Table>().is_some()) else {
        return 0;
    };
    if !grouped(ed, buf) {
        return 0;
    }
    let headers = b
        .items
        .iter()
        .filter_map(|(_, _, item)| item.payload.as_ref()?.downcast_ref::<TableRow>()?.group.as_ref())
        .map(|group| 1 + usize::from(group.after_another))
        .sum::<usize>();
    u32::try_from(headers).unwrap_or(u32::MAX)
}

fn refresh(ed: &mut Editor, buf: BufferId) {
    let view = ViewId::default();
    let look = ed.ext.get::<Faces>().copied().map(|faces| TableLook {
        faces,
        icons: opt(ed, TABLE_ICONS, buf, view),
        groups: opt(ed, TABLE_GROUPS, buf, view),
        size: opt(ed, TABLE_SIZE, buf, view),
    });
    let Some(b) = ed.buffers.get_mut(buf) else {
        return;
    };
    match look {
        Some(look) => b.ext.insert(LineLookSlot(Arc::new(look))),
        None => b.ext.remove::<LineLookSlot>(),
    };
}

fn look_changed(cx: &mut Cx<'_>, _args: &[Value]) -> Result<Value, CmdError> {
    let ed = cx.editor();
    let tables: Vec<BufferId> = ed
        .buffers
        .iter()
        .filter(|(_, b)| b.ext.get::<Table>().is_some())
        .map(|(id, _)| id)
        .collect();
    for buf in tables {
        refresh(ed, buf);
    }
    Ok(Value::Nil)
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    let fg = |fg: &str| palette_face(Some(fg), None);
    let bold = |fg: &str| FaceSpec {
        weight: Some(Weight(700)),
        ..palette_face(Some(fg), None)
    };
    let tint_bar = |reg: &mut Registrar<'_>, name: &str, tint: &str, bar: &str| {
        (
            reg.face(&format!("list-table-{name}-line"), palette_face(None, Some(tint))),
            reg.face(&format!("list-table-{name}-bar"), fg(bar)),
        )
    };
    let faces = Faces {
        icon: reg.face("list-table-icon", fg("fg-muted")),
        detail: reg.face("list-table-detail", fg("quartz0")),
        column: reg.face("list-table-column", fg("quartz0")),
        current: reg.face(
            "list-table-current",
            FaceSpec {
                weight: Some(Weight(700)),
                ..FaceSpec::default()
            },
        ),
        modified: reg.face(
            "list-table-modified",
            FaceSpec {
                fg: Some(ColorRef::Palette(Arc::from("niagara2"))),
                ..FaceSpec::default()
            },
        ),
        read_only: reg.face("list-table-read-only", fg("fg-muted")),
        group_title: reg.face("list-table-group", bold("quartz1")),
        group_count: reg.face("list-table-group-count", fg("quartz0")),
        marks: [
            tint_bar(reg, "marked", "niagara0", "niagara2"),
            tint_bar(reg, "flagged", "bg-red-muted", "red"),
        ],
    };
    reg.extension(faces);
    Ok(())
}
