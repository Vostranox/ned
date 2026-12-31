// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::io::ErrorKind;
use std::ops::Range;
use std::path::Path;

use ned_base::{BufferId, CancelToken, ColumnUnit, FileLocation, Pos, ViewId};
use ned_platform::fs::FileKind;
use ned_text::{RegionState, Selection, SelectionSet, Text};

use crate::command::args::cancellable;
use crate::{AsyncCx, CmdError, Editor};

#[derive(Clone, Copy, Debug)]
pub enum VisitPosition {
    /// A protocol position with zero-based line and column, the column in UTF-16 code units.
    Utf16(u32, u32),
    /// Path suffixes count lines and character columns from one.
    InPath(FileLocation),
}

impl VisitPosition {
    /// An explicit line takes precedence over a location in the path.
    pub async fn resolve<'a>(
        core: &AsyncCx,
        path: &'a Path,
        line: Option<u32>,
        col: Option<u32>,
        path_location: Option<bool>,
        cancel: &CancelToken,
    ) -> Result<(&'a Path, Option<Self>), CmdError> {
        let (file, location) = if path_location == Some(true) {
            resolve(core, path, cancel).await?
        } else {
            (path, None)
        };
        let at = line.map(|line| Self::Utf16(line, col.unwrap_or(0)));
        Ok((file, at.or(location.map(Self::InPath))))
    }

    pub fn apply(self, ed: &mut Editor, view: ViewId, buffer: BufferId) {
        match self {
            Self::Utf16(line, col) => crate::edit_session::go_to(ed, view, buffer, line, col),
            Self::InPath(location) => apply(location, ed, view, buffer),
        }
    }
}

pub async fn resolve<'a>(
    core: &AsyncCx,
    path: &'a Path,
    cancel: &CancelToken,
) -> Result<(&'a Path, Option<FileLocation>), CmdError> {
    if path.to_str().and_then(FileLocation::split).is_none() {
        return Ok((path, None));
    }
    existing(core, path, cancel).await?.ok_or_else(|| missing(path))
}

pub(super) fn missing(path: &Path) -> CmdError {
    CmdError::failed(
        ned_base::ErrorKind::NotFound,
        &format!("No file for location {}", path.display()),
    )
}

async fn kind(core: &AsyncCx, path: &Path, cancel: &CancelToken) -> Result<Option<FileKind>, CmdError> {
    match cancellable(cancel, core.services().vfs.stat(path)).await? {
        Ok(stat) => Ok(Some(stat.kind)),
        Err(e)
            if matches!(
                e.kind(),
                ErrorKind::NotFound | ErrorKind::InvalidInput | ErrorKind::InvalidFilename
            ) =>
        {
            Ok(None)
        }
        Err(e) => Err(CmdError::failed(
            ned_base::ErrorKind::of_io(&e),
            &format!("Cannot check {}: {e}", path.display()),
        )),
    }
}

/// Try the literal name first. A location suffix must refer to an existing regular file.
pub async fn existing<'a>(
    core: &AsyncCx,
    path: &'a Path,
    cancel: &CancelToken,
) -> Result<Option<(&'a Path, Option<FileLocation>)>, CmdError> {
    for (file, location) in interpretations(path) {
        cancel.check()?;
        if let Some(kind) = kind(core, file, cancel).await?
            && (location.is_none() || kind == FileKind::File)
        {
            return Ok(Some((file, location)));
        }
    }
    Ok(None)
}

pub fn interpretations(path: &Path) -> impl Iterator<Item = (&Path, Option<FileLocation>)> {
    let name = path.to_str().unwrap_or_default();
    let base = FileLocation::split(name);
    // A copied line of a file named "log:10" also looks like a line and column of "log".
    let numbered_name = base.and_then(|(file, location)| {
        let FileLocation::Point { column, .. } = location else {
            return None;
        };
        let (prefix, _) = name.strip_suffix(':').unwrap_or(name).rsplit_once(':')?;
        (prefix != file).then_some((
            prefix,
            FileLocation::Point {
                line: column,
                column: 1,
            },
        ))
    });
    std::iter::once((path, None)).chain(
        [base, numbered_name]
            .into_iter()
            .flatten()
            .map(|(file, at)| (Path::new(file), Some(at))),
    )
}

pub fn selected_suffix(ed: &Editor, view: ViewId, buffer: BufferId) -> Option<String> {
    let view = ed.views.get(view).filter(|v| v.buffer == buffer)?;
    let region = crate::select::ops::active_region(&view.sels, view.sels.primary())?;
    Some(region_suffix(ed.buffers.get(buffer)?.text(), region))
}

fn region_suffix(text: &Text, region: Range<Pos>) -> String {
    let (first, last) = crate::select::ops::region_lines(text, &region);
    if first == last {
        format!(":{}", first + 1)
    } else {
        format!(":{}-{}", first + 1, last + 1)
    }
}

/// The window may have switched buffers while the file loaded.
pub fn apply(location: FileLocation, ed: &mut Editor, view: ViewId, buffer: BufferId) {
    ed.flush(buffer);
    let Some(b) = ed.buffers.get(buffer) else { return };
    let text = b.text();
    let (head, mark) = match location {
        FileLocation::Point { line, column } => (
            text.from_line_col(line.saturating_sub(1), column.saturating_sub(1), ColumnUnit::Char),
            None,
        ),
        FileLocation::Lines { first, last } => (
            text.line_range(first.saturating_sub(1)).start,
            Some(text.line_range(last).start),
        ),
    };
    place(ed, view, buffer, head, mark);
}

/// An explicit jump replaces all cursors, including those restored with the buffer.
pub fn place(ed: &mut Editor, view: ViewId, buffer: BufferId, head: Pos, mark: Option<Pos>) {
    ed.flush(buffer);
    if let Some(v) = ed.views.get_mut(view).filter(|v| v.buffer == buffer) {
        v.sels = SelectionSet::new(head);
        // Set even an unmarked point so a saved place cannot replace an explicit jump to zero.
        v.sels.set(
            0,
            Selection {
                head,
                mark,
                goal: None,
            },
        );
        if mark.is_some() {
            v.sels.set_region(RegionState::Active);
        }
        crate::view::view::recenter(ed, view);
    }
}
