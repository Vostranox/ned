// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Captures and saved history release the engine lock between pages. Output can prune rows in
//! between, so a tracked cell tells how far the next page moved. If pruning reaches unread rows,
//! keep only the continuous tail. If the anchor is lost, take a fresh snapshot under one lock.

use std::ops::Range;
use std::sync::Arc;

use ned_base::{CancelToken, Cancelled};
use ned_core::CmdError;
use ned_vt::{Backend, GridRefId, Screen, ScreenPoint, TerminalBackend, VtError};

use crate::api::{checked_page, read_cells, read_range};
use crate::record::TerminalShared;
use crate::text::clamp_row;

pub(crate) trait Hold {
    fn hold<R>(&self, f: impl FnOnce(&mut Backend) -> R) -> R;
}

impl Hold for Arc<TerminalShared> {
    fn hold<R>(&self, f: impl FnOnce(&mut Backend) -> R) -> R {
        self.with_backend(f)
    }
}

/// Row numbers refer to the start of the read, before any intervening pruning.
#[derive(Clone, Debug)]
pub(crate) struct Span {
    pub(crate) rows: Range<u32>,
    /// Partial rows always join soft wraps.
    pub(crate) cells: Option<Range<ScreenPoint>>,
    pub(crate) unwrap: bool,
}

/// Where to resume after releasing the lock. Row numbers here count from the start of the read.
struct Resume {
    screen: Screen,
    cols: u16,
    next: u32,
    anchor: GridRefId,
    row: u64,
}

impl Resume {
    /// Track the last row of history. It stays fixed under new output and pruning reaches it last.
    fn new(vt: &mut Backend, next: u32, pruned: u32) -> Result<Self, Stop> {
        let history = vt.scrollbar().total.saturating_sub(u64::from(vt.size().rows));
        let row = clamp_row(history.saturating_sub(1));
        let anchor = vt
            .track(ScreenPoint { row, col: 0 })
            .map_err(|_| Stop::Overtaken)?;
        Ok(Self {
            screen: vt.screen(),
            cols: vt.size().cols,
            next,
            anchor,
            row: u64::from(row) + u64::from(pruned),
        })
    }

    fn pruned(self, vt: &mut Backend) -> Result<u32, Stop> {
        let at = vt.resolve(self.anchor);
        vt.untrack(self.anchor);
        if vt.screen() != self.screen || vt.size().cols != self.cols {
            return Err(Stop::Overtaken);
        }
        let at = at.ok_or(Stop::Overtaken)?;
        let lost = self.row.checked_sub(u64::from(at.row)).ok_or(Stop::Overtaken)?;
        Ok(clamp_row(lost))
    }
}

enum Stop {
    Overtaken,
    Failed(CmdError),
}

impl From<CmdError> for Stop {
    fn from(err: CmdError) -> Stop {
        Stop::Failed(err)
    }
}

impl From<Cancelled> for Stop {
    fn from(err: Cancelled) -> Stop {
        Stop::Failed(err.into())
    }
}

/// Call off the core. Losing the anchor can require reading all pages under one lock.
pub(crate) fn read(
    engine: &impl Hold,
    cancel: &CancelToken,
    span: impl Fn(&mut Backend) -> Option<Span>,
) -> Result<Option<String>, CmdError> {
    read_until(engine, cancel, span, |_| None)
}

/// A footer may be added to the live screen between pages. Clip each page to the
/// boundary in the same grid snapshot, including a restart after pruning.
pub(crate) fn read_until(
    engine: &impl Hold,
    cancel: &CancelToken,
    span: impl Fn(&mut Backend) -> Option<Span>,
    end: impl Fn(&Backend) -> Option<u32>,
) -> Result<Option<String>, CmdError> {
    let bounded = |vt: &mut Backend| {
        let mut span = span(vt)?;
        if let Some(row) = end(vt) {
            span.rows.end = span.rows.end.min(row);
        }
        Some(span)
    };
    match read_paged(engine, cancel, bounded, &end) {
        Err(Stop::Failed(err)) => Err(err),
        Err(Stop::Overtaken) => engine.hold(|vt| {
            cancel.check()?;
            let Some(span) = bounded(vt) else {
                return Ok(None);
            };
            read_range(span.rows.clone(), cancel, |page, out| {
                read_page(vt, &span, 0, page, out)
            })
            .map(Some)
        }),
        Ok(text) => Ok(text),
    }
}

fn read_paged(
    engine: &impl Hold,
    cancel: &CancelToken,
    span: impl Fn(&mut Backend) -> Option<Span>,
    end: impl Fn(&Backend) -> Option<u32>,
) -> Result<Option<String>, Stop> {
    cancel.check()?;
    let mut out = String::new();
    let started = engine.hold(|vt| {
        let span = span(vt)?;
        let first = read_from(vt, &span, 0, span.rows.start, &mut out);
        Some((span, first))
    });
    let Some((mut span, mut page)) = started else {
        return Ok(None);
    };
    while let Some(resume) = page? {
        page = engine.hold(|vt| {
            let next = resume.next;
            let pruned = resume.pruned(vt)?;
            cancel.check()?;
            if let Some(row) = end(vt) {
                span.rows.end = span.rows.end.min(row.saturating_add(pruned));
            }
            read_from(vt, &span, pruned, next, &mut out)
        });
    }
    cancel.check()?;
    Ok(Some(out))
}

fn read_from(
    vt: &mut Backend,
    span: &Span,
    pruned: u32,
    row: u32,
    out: &mut String,
) -> Result<Option<Resume>, Stop> {
    let end = span.rows.end;
    if row >= end {
        return Ok(None);
    }
    let from = row.max(pruned);
    if from > row {
        out.clear();
    }
    if from >= end {
        return Err(Stop::Overtaken);
    }
    let next = checked_page(from..end, |page| read_page(vt, span, pruned, page, out))?;
    (next < end).then(|| Resume::new(vt, next, pruned)).transpose()
}

fn read_page(
    vt: &Backend,
    span: &Span,
    pruned: u32,
    page: Range<u32>,
    out: &mut String,
) -> Result<u32, VtError> {
    let page = page.start - pruned..page.end - pruned;
    let Some(cells) = &span.cells else {
        return vt.read_plain_rows(page, span.unwrap, out);
    };
    let now = |at: ScreenPoint| {
        at.row
            .checked_sub(pruned)
            .map_or(ScreenPoint { row: 0, col: 0 }, |row| ScreenPoint { row, ..at })
    };
    read_cells(vt, &(now(cells.start)..now(cells.end)), page, out)
}
