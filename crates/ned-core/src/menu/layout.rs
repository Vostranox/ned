// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Menu cards keep column positions stable as values change. Reuse argument and suffix
//! layouts independently while the width and their visible items stay the same.
//! Columns follow `transient--insert-group` (transient.el, GPL-3.0-or-later).

use std::ops::Range;
use std::sync::Arc;

use super::engine::{MenuKey, Shown};
use super::spec::{MenuSpec, OptionKind, Suffix};
use crate::redisplay::{cells, cut, ellipsized};

const CARD_GAP: usize = 4;
const KEY_GAP: &str = "  ";
const FLAG_GAP: &str = "   ";

const ARGUMENT_COLUMNS: usize = 3;
/// Target rows per argument column. Narrow cards may need taller columns.
const ARGUMENT_ROWS: usize = 4;

/// Minimum space after a flag for typed input. Also caps each nonfinal column's extra share.
const VALUE_ROOM: usize = 16;

/// Allow descriptions to use part of the gap so marking a choice doesn't move columns.
const GROW: usize = 2;

const ON: &str = "●";
const OFF: &str = "○";

pub(super) const HINT_GAP: &str = "   ";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Card<'a> {
    pub(super) bottom: Option<&'a str>,
    pub(super) hint: &'a str,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Look {
    Title,
    Group,
    On,
    Hint,
    Key,
    Active,
    Inactive,
    Inapt,
    Plain,
}

/// A suffix's explicit face overrides its default look.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Piece {
    pub(super) text: Arc<str>,
    pub(super) look: Look,
    pub(super) item: Option<MenuKey>,
    pub(super) face: Option<Arc<str>>,
}

pub(super) type Line = Vec<Piece>;

#[derive(Clone, Debug, Default)]
struct Cell {
    pieces: Vec<Piece>,
    width: usize,
    /// The item and full description to echo if the suffix is cut ([`Cell::cut_to`]).
    whole: Option<(MenuKey, Arc<str>)>,
}

impl Cell {
    fn push(&mut self, text: &str, look: Look, item: Option<MenuKey>) {
        self.push_faced(text, look, item, None);
    }

    fn push_faced(&mut self, text: &str, look: Look, item: Option<MenuKey>, face: Option<Arc<str>>) {
        if text.is_empty() {
            return;
        }
        self.width += cells(text);
        self.pieces.push(Piece {
            text: Arc::from(text),
            look,
            item,
            face,
        });
    }

    fn heading(title: &str, look: Look) -> Cell {
        let mut cell = Cell::default();
        cell.push(title, look, None);
        cell
    }

    fn cut_to(&mut self, room: usize) -> Option<(MenuKey, String)> {
        if self.width <= room {
            return None;
        }
        let mut kept: Vec<Piece> = Vec::new();
        let mut used = 0;
        for piece in std::mem::take(&mut self.pieces) {
            let w = cells(&piece.text);
            if used + w < room {
                used += w;
                kept.push(piece);
                continue;
            }
            let text = ellipsized(&piece.text, room - used);
            used += cells(&text);
            kept.push(Piece {
                text: Arc::from(text),
                ..piece
            });
            break;
        }
        self.pieces = kept;
        self.width = used;
        self.whole.as_ref().map(|(item, desc)| (*item, desc.to_string()))
    }

    fn padded(text: &str, width: usize) -> String {
        format!("{text}{}", " ".repeat(width.saturating_sub(cells(text))))
    }

    fn suffix(
        item: MenuKey,
        suffix: &Suffix,
        spans: &[(Range<u32>, Arc<str>)],
        key_width: usize,
        inapt: bool,
    ) -> Cell {
        let mut cell = Cell {
            whole: Some((item, Arc::clone(&suffix.desc))),
            ..Cell::default()
        };
        let item = Some(item);
        if inapt {
            cell.push(&Cell::padded(&suffix.key, key_width), Look::Inapt, item);
            cell.push(&format!("{KEY_GAP}{}", suffix.desc), Look::Inapt, item);
            return cell;
        }
        cell.push(&Cell::padded(&suffix.key, key_width), Look::Key, item);
        cell.push(KEY_GAP, Look::Plain, item);
        let desc = &*suffix.desc;
        let mut at = 0;
        for (range, face) in runs(desc, spans) {
            cell.push(&desc[at..range.start], Look::Plain, item);
            cell.push_faced(&desc[range.clone()], Look::Plain, item, Some(Arc::clone(face)));
            at = range.end;
        }
        cell.push(&desc[at..], Look::Plain, item);
        cell
    }

    fn argument(argument: &Argument, flag: &str, widths: (usize, usize)) -> Cell {
        let item = Some(argument.item);
        let (mark, mark_look, flag_look) = if argument.on {
            (ON, Look::On, Look::Active)
        } else {
            (OFF, Look::Inactive, Look::Inactive)
        };
        let mut cell = Cell::default();
        cell.push(&Cell::padded(&argument.key, widths.0), Look::Key, item);
        cell.push(KEY_GAP, Look::Plain, item);
        cell.push(mark, mark_look, item);
        cell.push(
            &format!(" {}", Cell::padded(&argument.desc, widths.1)),
            Look::Plain,
            item,
        );
        cell.push(FLAG_GAP, Look::Plain, item);
        cell.push(flag, flag_look, item);
        cell
    }
}

fn runs<'s>(
    desc: &str,
    spans: &'s [(Range<u32>, Arc<str>)],
) -> impl Iterator<Item = (Range<usize>, &'s Arc<str>)> {
    let mut end = 0;
    spans.iter().filter_map(move |(range, face)| {
        let range = usize::try_from(range.start).ok()?..usize::try_from(range.end).ok()?;
        let fits = end <= range.start
            && range.start < range.end
            && desc.is_char_boundary(range.start)
            && desc.is_char_boundary(range.end)
            && range.end <= desc.len();
        fits.then(|| {
            end = range.end;
            (range, face)
        })
    })
}

struct Argument {
    item: MenuKey,
    key: Arc<str>,
    desc: Arc<str>,
    flag: String,
    /// The widest flag in cells, counting the current value, the unset form and each choice.
    room: usize,
    /// Reserve at least `VALUE_ROOM` past the flag for typed values.
    wanted: usize,
    on: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Arrangement {
    width: usize,
    arguments: Option<ArgumentColumns>,
    suffixes: Packing,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ArgumentColumns {
    items: Vec<MenuKey>,
    rows: usize,
    rooms: Vec<usize>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Packing {
    items: Vec<MenuKey>,
    rows: Vec<PackedRow>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PackedRow {
    /// Each block's column starts in group order.
    blocks: Vec<Vec<usize>>,
    /// A single column wider than the card stays whole when the menu opens.
    width: usize,
}

#[derive(Clone, Debug)]
pub(super) struct Laid {
    pub(super) lines: Vec<Line>,
    pub(super) arranged: Arrangement,
    pub(super) cut: Vec<(MenuKey, String)>,
}

fn flag_at(key: usize, desc: usize) -> usize {
    key + cells(KEY_GAP) + cells(ON) + 1 + desc + cells(FLAG_GAP)
}

fn label_widths(chunk: &[Argument]) -> (usize, usize) {
    let key = chunk.iter().map(|a| cells(&a.key)).max().unwrap_or(0);
    let desc = chunk.iter().map(|a| cells(&a.desc)).max().unwrap_or(0);
    (key, desc)
}

fn arrange(arguments: &[Argument], width: usize) -> ArgumentColumns {
    let most = arguments.len().div_ceil(ARGUMENT_ROWS).clamp(1, ARGUMENT_COLUMNS);
    // Per column, keep the flag offset, flag width and whether to reserve room for input.
    let columns = |count: usize| {
        let rows = arguments.len().div_ceil(count).max(1);
        let columns: Vec<(usize, usize, bool)> = arguments
            .chunks(rows)
            .map(|chunk| {
                let (key, desc) = label_widths(chunk);
                let room = chunk.iter().map(|a| a.wanted).max().unwrap_or(0);
                let typed = chunk.iter().any(|a| a.wanted > a.room);
                (flag_at(key, desc), room, typed)
            })
            .collect();
        (rows, columns)
    };
    let heading = cells("Arguments");
    let used = |columns: &[(usize, usize, bool)]| {
        let cells: usize = columns.iter().map(|(at, room, _)| at + room).sum();
        cells + CARD_GAP * columns.len().saturating_sub(1)
    };
    let (rows, columns) = (1..=most)
        .rev()
        .map(columns)
        .find(|(_, c)| heading.max(used(c)) <= width)
        .unwrap_or_else(|| columns(1));
    let mut rooms: Vec<usize> = columns.iter().map(|(_, room, _)| *room).collect();
    // The last column gets the remaining width after typed values take their share.
    let typed: Vec<usize> = (0..columns.len().saturating_sub(1))
        .filter(|&j| columns[j].2)
        .collect();
    if !typed.is_empty() && width != usize::MAX {
        let share = (width.saturating_sub(used(&columns)) / typed.len()).min(VALUE_ROOM);
        for j in typed {
            rooms[j] += share;
        }
    }
    let count = rooms.len();
    if count > 0 {
        let before: usize = columns
            .iter()
            .zip(&rooms)
            .take(count - 1)
            .map(|((at, _, _), room)| at + room + CARD_GAP)
            .sum();
        let (at, _, _) = columns[count - 1];
        rooms[count - 1] = width.saturating_sub(before + at);
    }
    ArgumentColumns {
        items: arguments.iter().map(|a| a.item).collect(),
        rows,
        rooms,
    }
}

fn argument_columns(
    arguments: &[Argument],
    arranged: &ArgumentColumns,
    cut_flags: &mut Vec<(MenuKey, String)>,
) -> Vec<Column> {
    let count = arranged.rooms.len();
    arguments
        .chunks(arranged.rows.max(1))
        .zip(&arranged.rooms)
        .enumerate()
        .map(|(j, (chunk, &room))| {
            let widths = label_widths(chunk);
            let cells = chunk
                .iter()
                .map(|a| {
                    if cells(&a.flag) <= room {
                        return Cell::argument(a, &a.flag, widths);
                    }
                    cut_flags.push((a.item, a.flag.clone()));
                    Cell::argument(a, &cut(&a.flag, room), widths)
                })
                .collect();
            Column {
                cells,
                fixed: (j + 1 < count).then(|| flag_at(widths.0, widths.1) + room),
            }
        })
        .collect()
}

#[derive(Clone, Debug, Default)]
struct Column {
    cells: Vec<Cell>,
    fixed: Option<usize>,
}

impl Column {
    fn width(&self) -> usize {
        self.fixed
            .unwrap_or_else(|| self.cells.iter().map(|c| c.width).max().unwrap_or(0))
    }
}

#[derive(Clone, Debug)]
struct Block {
    heading: Option<Cell>,
    columns: Vec<Column>,
}

impl Block {
    fn width(&self, gap: usize) -> usize {
        let columns: usize = self.columns.iter().map(Column::width).sum();
        let gaps = gap * self.columns.len().saturating_sub(1);
        self.heading.as_ref().map_or(0, |h| h.width).max(columns + gaps)
    }

    fn rows(&self) -> usize {
        let cells = self.columns.iter().map(|c| c.cells.len()).max().unwrap_or(0);
        usize::from(self.heading.is_some()) + cells
    }

    /// Keep a single wide column intact. Continuations omit the heading.
    fn fitted(self, width: usize, gap: usize) -> Vec<Block> {
        if self.width(gap) <= width {
            return vec![self];
        }
        let mut blocks: Vec<Block> = Vec::new();
        let mut heading = self.heading;
        let mut columns: Vec<Column> = Vec::new();
        let mut used = 0;
        for column in self.columns {
            let w = column.width();
            let heading_width = heading.as_ref().map_or(0, |h| h.width);
            if !columns.is_empty() && heading_width.max(used + gap + w) > width {
                blocks.push(Block {
                    heading: heading.take(),
                    columns: std::mem::take(&mut columns),
                });
            }
            used = if columns.is_empty() { w } else { used + gap + w };
            columns.push(column);
        }
        blocks.push(Block { heading, columns });
        blocks
    }
}

pub(super) fn layout(
    spec: &MenuSpec,
    args: &[Arc<str>],
    detail: u8,
    width: usize,
    arranged: Option<&Arrangement>,
    card: Card<'_>,
    shown_as: &dyn Fn(usize, usize) -> Shown,
) -> Laid {
    let shown = |l: u8| MenuSpec::shows(l, detail);
    let switches = spec
        .switches
        .iter()
        .enumerate()
        .filter(|(_, s)| s.visible(detail, args));
    let options = spec
        .options
        .iter()
        .enumerate()
        .filter(|(_, o)| o.visible(detail, args));
    let arguments: Vec<Argument> = switches
        .map(|(i, s)| Argument {
            item: MenuKey::Switch(i),
            key: Arc::clone(&s.key),
            desc: Arc::clone(&s.desc),
            flag: s.arg.to_string(),
            room: cells(&s.arg),
            wanted: cells(&s.arg),
            on: s.is_on(args),
        })
        .chain(options.map(|(i, o)| {
            let set = o.arguments(&o.values(args));
            let unset = match o.kind {
                OptionKind::Switches => format!("[{}]", o.choices.join("|")),
                _ => o.arg.to_string(),
            };
            let typed = o.choices.is_empty() && o.kind != OptionKind::Switches;
            let at_least = if typed { cells(&unset) + VALUE_ROOM } else { 0 };
            let flag = if set.is_empty() {
                unset.clone()
            } else {
                set.join(" ")
            };
            let room = o
                .choices
                .iter()
                .map(|c| o.arguments(std::slice::from_ref(c)).join(" "))
                .chain([unset, flag.clone()])
                .map(|form| cells(&form))
                .max()
                .unwrap_or(0);
            Argument {
                item: MenuKey::Option(i),
                key: Arc::clone(&o.key),
                desc: Arc::clone(&o.desc),
                flag,
                room,
                wanted: room.max(at_least),
                on: !set.is_empty(),
            }
        }))
        .collect();
    let kept = arranged.filter(|a| a.width == width);
    let mut cut_flags = Vec::new();
    let columns = (!arguments.is_empty()).then(|| {
        let kept = kept
            .and_then(|a| a.arguments.as_ref())
            .filter(|c| c.items.iter().copied().eq(arguments.iter().map(|x| x.item)));
        kept.cloned().unwrap_or_else(|| arrange(&arguments, width))
    });
    let arguments = columns.as_ref().map(|columns| Block {
        heading: Some(Cell::heading("Arguments", Look::Group)),
        columns: argument_columns(&arguments, columns, &mut cut_flags),
    });
    let mut blocks: Vec<Block> = Vec::new();
    let mut suffixes: Vec<MenuKey> = Vec::new();
    for (g, group) in spec.groups.iter().enumerate() {
        let items: Vec<(MenuKey, &Suffix, bool)> = group
            .suffixes
            .iter()
            .enumerate()
            .filter(|(_, s)| shown(s.detail))
            .filter_map(|(i, s)| match shown_as(g, i) {
                Shown::Apt => Some((MenuKey::Suffix(g, i), s, false)),
                Shown::Inapt => Some((MenuKey::Suffix(g, i), s, true)),
                Shown::Hidden => None,
            })
            .collect();
        if items.is_empty() {
            continue;
        }
        let key_width = items.iter().map(|(_, s, _)| cells(&s.key)).max().unwrap_or(0);
        suffixes.extend(items.iter().map(|(item, _, _)| *item));
        let cells = items
            .into_iter()
            .map(|(item, suffix, inapt)| {
                let spans = match item {
                    MenuKey::Suffix(g, i) => spec.spans_of(g, i),
                    _ => &[],
                };
                Cell::suffix(item, suffix, spans, key_width, inapt)
            })
            .collect();
        let column = Column { cells, fixed: None };
        match blocks.last_mut() {
            Some(block) if group.title.is_empty() => block.columns.push(column),
            _ => blocks.push(Block {
                heading: (!group.title.is_empty()).then(|| Cell::heading(&group.title, Look::Group)),
                columns: vec![column],
            }),
        }
    }
    let kept = kept
        .map(|a| &a.suffixes)
        .filter(|p| p.items == suffixes && width != usize::MAX);
    let (rows, packing) = match kept {
        Some(packing) => (
            frozen_rows(blocks, packing, width, &mut cut_flags),
            packing.clone(),
        ),
        None => {
            let rows = pack(blocks, width, CARD_GAP);
            let packing = Packing {
                items: suffixes,
                rows: starts(&rows),
            };
            (rows, packing)
        }
    };
    Laid {
        lines: card_lines(spec, arguments, rows, width, card),
        arranged: Arrangement {
            width,
            arguments: columns,
            suffixes: packing,
        },
        cut: cut_flags,
    }
}

fn starts(rows: &[Vec<Block>]) -> Vec<PackedRow> {
    rows.iter()
        .map(|row| {
            let mut x = 0;
            let blocks = row
                .iter()
                .map(|block| {
                    let mut column_x = x;
                    let starts = block
                        .columns
                        .iter()
                        .map(|column| {
                            let at = column_x;
                            column_x += column.width() + CARD_GAP;
                            at
                        })
                        .collect();
                    x += block.width(CARD_GAP) + CARD_GAP;
                    starts
                })
                .collect();
            PackedRow {
                blocks,
                width: x.saturating_sub(CARD_GAP),
            }
        })
        .collect()
}

/// Keep the last column at least as wide as when the menu opened, even if it overflowed.
fn frozen_rows(
    blocks: Vec<Block>,
    packing: &Packing,
    width: usize,
    cut: &mut Vec<(MenuKey, String)>,
) -> Vec<Vec<Block>> {
    let mut columns = blocks.into_iter().flat_map(|block| {
        let mut heading = block.heading;
        block
            .columns
            .into_iter()
            .map(move |column| (heading.take(), column))
    });
    let mut rows = Vec::new();
    for packed in &packing.rows {
        let row = &packed.blocks;
        let width = width.max(packed.width);
        let starts: Vec<usize> = row.iter().flatten().copied().collect();
        let mut following = starts.iter().skip(1);
        let mut blocks = Vec::new();
        for (i, block) in row.iter().enumerate() {
            let mut heading = None;
            let mut kept = Vec::new();
            for (j, &at) in block.iter().enumerate() {
                let Some((head, mut column)) = columns.next() else {
                    break;
                };
                if j == 0 {
                    heading = head;
                }
                let next = following.next().copied();
                let fixed = next.map(|n| n.saturating_sub(at + CARD_GAP));
                let room = fixed.map_or(width.saturating_sub(at), |f| f + GROW);
                for cell in &mut column.cells {
                    cut.extend(cell.cut_to(room));
                }
                column.fixed = fixed;
                kept.push(column);
            }
            let span = match (block.first(), row.get(i + 1).and_then(|next| next.first())) {
                (Some(&first), Some(&after)) => after.saturating_sub(first + CARD_GAP),
                (Some(&first), None) => width.saturating_sub(first),
                _ => 0,
            };
            if let Some(h) = heading.as_mut() {
                h.cut_to(span);
            }
            blocks.push(Block {
                heading,
                columns: kept,
            });
        }
        rows.push(blocks);
    }
    rows
}

fn card_lines(
    spec: &MenuSpec,
    arguments: Option<Block>,
    blocks: Vec<Vec<Block>>,
    width: usize,
    Card { bottom, hint }: Card<'_>,
) -> Vec<Line> {
    let under = arguments
        .iter()
        .chain(blocks.iter().flatten())
        .next()
        .and_then(|b| b.heading.as_ref())
        .and_then(|h| h.pieces.first())
        .map(|p| p.text.as_ref());
    let mut rows: Vec<Vec<Line>> = Vec::new();
    if !spec.title.is_empty() && !under.is_some_and(|heading| heading.eq_ignore_ascii_case(&spec.title)) {
        let mut title = Cell::heading(&spec.title, Look::Title);
        if let Some(subject) = spec.subject.as_deref().filter(|s| !s.is_empty()) {
            title.push(&format!("{FLAG_GAP}{subject}"), Look::Group, None);
        }
        rows.push(vec![title.pieces]);
    }
    if let Some(block) = arguments {
        rows.push(row_lines(&[block], CARD_GAP));
    }
    for row in blocks {
        rows.push(row_lines(&row, CARD_GAP));
    }
    let right = if width == usize::MAX {
        rows.iter().flatten().map(line_width).max().unwrap_or(0)
    } else {
        width
    };
    rows.push(vec![bottom_row(bottom, hint, right, width)]);
    let mut lines: Vec<Line> = Vec::new();
    for row in rows {
        if !lines.is_empty() {
            lines.push(Line::new());
        }
        lines.extend(row);
    }
    lines
}

fn line_width(line: &Line) -> usize {
    line.iter().map(|p| cells(&p.text)).sum()
}

fn bottom_row(bottom: Option<&str>, hint: &str, right: usize, width: usize) -> Line {
    let mut cell = Cell::default();
    match bottom {
        Some(text) => cell.push(&cut(text, width), Look::Hint, None),
        None => {
            let hint = cut(hint, width);
            let pad = right.saturating_sub(cells(&hint));
            if pad > 0 {
                cell.push(&" ".repeat(pad), Look::Plain, None);
            }
            cell.push(&hint, Look::Hint, None);
        }
    }
    cell.pieces
}

fn pack(blocks: Vec<Block>, width: usize, gap: usize) -> Vec<Vec<Block>> {
    let mut rows: Vec<Vec<Block>> = Vec::new();
    let mut used = 0;
    for block in blocks.into_iter().flat_map(|b| b.fitted(width, gap)) {
        let w = block.width(gap);
        match rows.last_mut() {
            Some(row) if used + gap + w <= width => {
                used += gap + w;
                row.push(block);
            }
            _ => {
                used = w;
                rows.push(vec![block]);
            }
        }
    }
    rows
}

fn row_lines(row: &[Block], gap: usize) -> Vec<Line> {
    let mut placed: Vec<Vec<(usize, &Cell)>> =
        vec![Vec::new(); row.iter().map(Block::rows).max().unwrap_or(0)];
    let mut x = 0;
    for block in row {
        if let Some(heading) = &block.heading {
            placed[0].push((x, heading));
        }
        let first = usize::from(block.heading.is_some());
        let mut column_x = x;
        for column in &block.columns {
            for (i, cell) in column.cells.iter().enumerate() {
                placed[first + i].push((column_x, cell));
            }
            column_x += column.width() + gap;
        }
        x += block.width(gap) + gap;
    }
    placed.into_iter().map(|cells| line_of(&cells)).collect()
}

fn line_of(cells: &[(usize, &Cell)]) -> Line {
    let mut line = Line::new();
    let mut at = 0;
    for (x, cell) in cells {
        if *x > at {
            line.push(Piece {
                text: Arc::from(" ".repeat(x - at)),
                look: Look::Plain,
                item: None,
                face: None,
            });
        }
        line.extend(cell.pieces.iter().cloned());
        at = x + cell.width;
    }
    line
}
