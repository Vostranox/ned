// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! `buffer.list` and buffer switcher exports share a row format.
//! A restored placeholder represents the file. Its own text and flags say nothing about the
//! file's size or permissions.

use std::ops::Range;
use std::sync::Arc;

use ned_base::{BufferId, Pos};

use super::table::{GroupHeader, MarkTint, TableRow};
use super::{Item, ItemKind, Target};
use crate::buffer::kind::Group;
use crate::buffer::lifecycle::PLAIN;
use crate::buffer::{BufferFlags, BufferKind};
use crate::decor::icon::{Icon, buffer_icon};
use crate::editor::Editor;
use crate::files::visit::abbreviate_dir;
use crate::files::{SizeFlavor, human_readable};
use crate::session::restore::is_placeholder;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    pub buffer: BufferId,
    pub current: bool,
    /// Whether it is read-only (or still loading); never a placeholder.
    pub read_only: bool,
    pub modified: bool,
    pub name: Arc<str>,
    pub mode: Arc<str>,
    pub file: String,
    pub group: Group,
    pub icon: Icon,
    pub detail: Option<Arc<str>>,
    pub size: Option<usize>,
}

pub struct Export {
    pub header: String,
    pub rows: Vec<Row>,
}

impl Row {
    pub fn size_text(&self) -> Option<String> {
        self.size
            .map(|size| human_readable(size as u64, SizeFlavor::Plain, ""))
    }

    pub fn of(ed: &Editor, id: BufferId, current: BufferId) -> Option<Row> {
        let b = ed.buffers.get(id)?;
        let placeholder = is_placeholder(b);
        let file = crate::buffer::name::file_path(b);
        Some(Row {
            buffer: id,
            current: id == current,
            read_only: !placeholder && b.flags.intersects(BufferFlags::READ_ONLY | BufferFlags::LOADING),
            modified: matches!(b.kind, BufferKind::File | BufferKind::Scratch) && b.modified(),
            name: Arc::clone(b.name()),
            // `plain` is the modes' internal root, hidden here as in the mode line.
            mode: ed
                .reg
                .modes
                .get(b.major)
                .filter(|_| b.major != PLAIN)
                .map_or_else(|| Arc::from(""), |m| Arc::clone(&m.name)),
            file: file
                .map(|f| ned_platform::path::shown(f).to_string())
                .unwrap_or_default(),
            group: Group::of(ed, &b.props),
            icon: buffer_icon(b),
            detail: match file {
                Some(file) => file.parent().map(|dir| Arc::from(abbreviate_dir(dir))),
                None => b.props.tag(b.name()).map(Arc::from),
            },
            size: (!placeholder).then(|| b.text().len()),
        })
    }
}

/// The mark columns that start a row and the space after them, which the table hides.
const MARK_COLUMNS: usize = 4;

const TABLE_MARKS: &[(usize, char, MarkTint)] = &[(0, 'D', MarkTint::Flagged), (2, 'S', MarkTint::Marked)];

pub fn row_text(row: &Row) -> String {
    let current = if row.current { '.' } else { ' ' };
    let read_only = if row.read_only { '%' } else { ' ' };
    let modified = if row.modified { '*' } else { ' ' };
    let line = format!(
        "{current}{read_only}{modified} {:<28} {:<14} {}",
        row.name, row.mode, row.file
    );
    line.trim_end().to_owned()
}

/// Only the first row of a group carries its header.
pub fn render(rows: &[Row], grouped: bool) -> (String, Vec<(Range<Pos>, Item)>) {
    let sizes: Vec<_> = rows.iter().map(Row::size_text).collect();
    let size_width = sizes
        .iter()
        .flatten()
        .map(|s| s.chars().count())
        .max()
        .unwrap_or(0);
    let mode_width = rows.iter().map(|r| r.mode.chars().count()).max().unwrap_or(0);
    let mut text = String::new();
    let mut items = Vec::with_capacity(rows.len());
    for (i, (row, size)) in rows.iter().zip(&sizes).enumerate() {
        let start = text.len();
        text.push_str(&row_text(row));
        let first = grouped && (i == 0 || rows[i - 1].group != row.group);
        let group = first.then(|| GroupHeader {
            title: Arc::from(row.group.title()),
            rows: rows[i..].iter().take_while(|r| r.group == row.group).count(),
            after_another: i > 0,
        });
        items.push((
            start..text.len(),
            row_item(row, size.as_deref(), size_width, mode_width, group),
        ));
        text.push('\n');
    }
    (text, items)
}

pub fn row_item(
    row: &Row,
    size: Option<&str>,
    size_width: usize,
    mode_width: usize,
    group: Option<GroupHeader>,
) -> Item {
    Item::new(ItemKind::Entry)
        .with_target(Target::Buffer(row.buffer))
        .with_payload(Arc::new(TableRow {
            icon: Some(row.icon),
            lead: 0..MARK_COLUMNS,
            title: MARK_COLUMNS..MARK_COLUMNS + row.name.len(),
            detail: row.detail.clone(),
            doc_face: None,
            current: row.current,
            modified: row.modified,
            read_only: row.read_only,
            size: size.map(|s| Arc::from(format!("{s:>size_width$}"))),
            columns: Some(Arc::from(format!("{:<mode_width$}", row.mode))),
            marks: TABLE_MARKS,
            group,
        }))
}
