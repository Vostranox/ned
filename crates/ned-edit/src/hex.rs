// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Hex views edit bytes in a separate, fixed-width text buffer.
//! Only the last row can be short. Reject edits and saves while loading.
//! A save can update the exact unsaved revision the rows came from.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, CancelToken, FaceId, FileLocation, ModeId, Pos, Prio, SubId, Version, ViewId};
use ned_core::buffer::kind::{BufferKindDef, BufferProps, Role, Visibility};
use ned_core::buffer::{BufferFlags, BufferKind, BufferSpec};
use ned_core::command::args::Initial;
use ned_core::command::{
    ArgSpec, ArgValue, Args, CmdError, CmdFlags, CmdResult, CommandDef, Handler, Invocation, StaticPlace,
    cancellable,
};
use ned_core::cx::{AsyncCx, Cx};
use ned_core::decor::lines::{LineLook, LineLookSlot, LineSight};
use ned_core::edit::commit::commit_buffer;
use ned_core::edit::{Caps, Origin};
use ned_core::editor::Editor;
use ned_core::event::bus::{Scope, Subscription};
use ned_core::event::kinds::EventKind;
use ned_core::face::palette_face;
use ned_core::files::encoding::{FileForm, encode};
use ned_core::files::save::{
    DiskVersion, FileRead, HexSource, WriteTarget, check_encoding, confirm_write_protected, source_mode,
    uncut, write_hex,
};
use ned_core::files::sync;
use ned_core::files::visit::{self, MAX_TEXT_BYTES, shown};
use ned_core::modal::{self, StateKind};
use ned_core::mode::activate::set_major;
use ned_core::mode::def::{Detect, ModeDef, ModeKind};
use ned_core::prompt::{Asker, ask};
use ned_core::redisplay::modeline::RunningActivity;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::TaskScope;
use ned_core::value::{Callback, Value};
use ned_core::value::{ScriptError, ScriptFn, ScriptTask, SourceLoc};
use ned_platform::fs::{Bytes, FileKind, Stat};
use ned_text::{ChangeSet, DecorKind, DecorScope, Decoration, Gravity, PreparedChange, Selection, Text};
use smallvec::SmallVec;

pub const MODE: &str = "hex";

pub const KIND: &str = ned_core::buffer::kind::HEX;

const ROW_BYTES: usize = 16;

/// Where the hex columns start: after the eight digits of the offset, a colon and a space.
const HEX_START: usize = 10;

/// Four hex digits for a pair of bytes and one space before the next pair.
const GROUP_WIDTH: usize = 5;

const HEX_WIDTH: usize = ROW_BYTES / 2 * GROUP_WIDTH - 1;

const ASCII_START: usize = HEX_START + HEX_WIDTH + 2;

/// Includes the newline so positions can be divided by the row length.
const ROW_LEN: usize = ASCII_START + ROW_BYTES + 1;

/// The expanded rows must fit under the text's 4 GiB limit and offsets must fit in eight digits.
pub const MAX_BYTES: u64 = (MAX_TEXT_BYTES - 1) / ROW_LEN as u64 * ROW_BYTES as u64;

/// Match both part sizes in `visit` and keep them multiples of `ROW_BYTES`.
const FIRST_PART: u64 = 256 * 1024;

const PART: u64 = 8 * 1024 * 1024;

const DIGITS: &[u8; 16] = b"0123456789abcdef";

/// `byte` indexes the byte within its row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cell {
    Nibble { byte: usize, low: bool },
    Ascii { byte: usize },
}

impl Cell {
    pub fn column(self) -> usize {
        match self {
            Cell::Nibble { byte, low } => {
                HEX_START + byte / 2 * GROUP_WIDTH + byte % 2 * 2 + usize::from(low)
            }
            Cell::Ascii { byte } => ASCII_START + byte,
        }
    }

    pub fn at(col: usize, len: usize) -> Option<Cell> {
        let cell = if (HEX_START..HEX_START + HEX_WIDTH).contains(&col) {
            let at = col - HEX_START;
            let digit = at % GROUP_WIDTH;
            if digit == GROUP_WIDTH - 1 {
                return None;
            }
            Cell::Nibble {
                byte: at / GROUP_WIDTH * 2 + digit / 2,
                low: digit % 2 == 1,
            }
        } else if (ASCII_START..ASCII_START + ROW_BYTES).contains(&col) {
            Cell::Ascii {
                byte: col - ASCII_START,
            }
        } else {
            return None;
        };
        (cell.byte() < len).then_some(cell)
    }

    pub fn byte(self) -> usize {
        match self {
            Cell::Nibble { byte, .. } | Cell::Ascii { byte } => byte,
        }
    }

    pub fn next(self, row: u64, total: u64) -> Pos {
        let row_len = row_len(row, total);
        let (row, cell) = match self {
            Cell::Nibble { byte, low: false } => (row, Cell::Nibble { byte, low: true }),
            Cell::Nibble { byte, low: true } if byte + 1 < row_len => (
                row,
                Cell::Nibble {
                    byte: byte + 1,
                    low: false,
                },
            ),
            Cell::Ascii { byte } if byte + 1 < row_len => (row, Cell::Ascii { byte: byte + 1 }),
            Cell::Nibble { .. } if has_row(row + 1, total) => (row + 1, Cell::Nibble { byte: 0, low: false }),
            Cell::Ascii { .. } if has_row(row + 1, total) => (row + 1, Cell::Ascii { byte: 0 }),
            last => (row, last),
        };
        position(row, cell)
    }
}

fn row_len(row: u64, total: u64) -> usize {
    let start = row.saturating_mul(ROW_BYTES as u64);
    usize::try_from(total.saturating_sub(start).min(ROW_BYTES as u64)).unwrap_or(ROW_BYTES)
}

fn has_row(row: u64, total: u64) -> bool {
    row.saturating_mul(ROW_BYTES as u64) < total
}

fn position(row: u64, cell: Cell) -> Pos {
    let at = row.saturating_mul(ROW_LEN as u64) + cell.column() as u64;
    Pos::try_from(at).unwrap_or(Pos::MAX)
}

pub fn cell_of(at: Pos, total: u64) -> Option<(u64, Cell)> {
    let row = (at / ROW_LEN) as u64;
    Cell::at(at % ROW_LEN, row_len(row, total)).map(|cell| (row, cell))
}

fn shown_char(b: u8) -> char {
    if (0x20..0x7f).contains(&b) {
        char::from(b)
    } else {
        '.'
    }
}

fn push_pair(out: &mut String, b: u8) {
    out.push(char::from(DIGITS[usize::from(b >> 4)]));
    out.push(char::from(DIGITS[usize::from(b & 0xf)]));
}

/// `start` must be a multiple of `ROW_BYTES`.
pub fn write_rows(out: &mut String, start: u64, bytes: &[u8]) {
    out.reserve(bytes.len().div_ceil(ROW_BYTES) * ROW_LEN);
    for (i, row) in bytes.chunks(ROW_BYTES).enumerate() {
        let from = out.len();
        let _ = write!(out, "{:08x}: ", start + (i * ROW_BYTES) as u64);
        for (j, &b) in row.iter().enumerate() {
            push_pair(out, b);
            if j % 2 == 1 && j + 1 < ROW_BYTES {
                out.push(' ');
            }
        }
        while out.len() - from < ASCII_START {
            out.push(' ');
        }
        out.extend(row.iter().map(|&b| shown_char(b)));
        out.push('\n');
    }
}

fn digit_value(c: u8) -> Option<u8> {
    char::from(c).to_digit(16).and_then(|d| u8::try_from(d).ok())
}

/// Read bytes from the hex pairs because `.` can stand for any nonprinting byte.
/// The ASCII column gives the row width. Errors report the first invalid line, counting from 1.
pub fn parse_rows(text: &str) -> Result<Vec<u8>, usize> {
    parse_chunks([text], text.len())
}

/// Like [`parse_rows`], copying only rows split across chunks.
pub fn parse_chunks<'a>(chunks: impl IntoIterator<Item = &'a str>, len: usize) -> Result<Vec<u8>, usize> {
    let mut rows = Rows {
        bytes: Vec::with_capacity(len / ROW_LEN * ROW_BYTES + ROW_BYTES),
        lines: 0,
        short: false,
    };
    let mut cut = String::new();
    for chunk in chunks {
        let mut rest = chunk;
        while let Some(end) = rest.find('\n') {
            if cut.is_empty() {
                rows.read(&rest[..end])?;
            } else {
                cut.push_str(&rest[..end]);
                rows.read(&cut)?;
                cut.clear();
            }
            rest = &rest[end + 1..];
        }
        if cut.len() + rest.len() >= ROW_LEN {
            return Err(rows.lines + 1);
        }
        cut.push_str(rest);
    }
    if !cut.is_empty() {
        return Err(rows.lines + 1);
    }
    Ok(rows.bytes)
}

struct Rows {
    bytes: Vec<u8>,
    lines: usize,
    /// A row held fewer than 16 bytes: it must be the last.
    short: bool,
}

impl Rows {
    fn read(&mut self, line: &str) -> Result<(), usize> {
        self.lines += 1;
        let line = line.as_bytes();
        if self.short || line.len() <= ASCII_START || line.len() >= ROW_LEN {
            return Err(self.lines);
        }
        let offset = line[..HEX_START - 2]
            .iter()
            .try_fold(0_usize, |n, &c| Some(n << 4 | usize::from(digit_value(c)?)));
        if offset != Some(self.bytes.len()) || &line[HEX_START - 2..HEX_START] != b": " {
            return Err(self.lines);
        }
        let count = line.len() - ASCII_START;
        let mut end = HEX_START;
        for byte in 0..count {
            let hi = Cell::Nibble { byte, low: false }.column();
            if hi != end && line[end] != b' ' {
                return Err(self.lines);
            }
            let h = digit_value(line[hi]).ok_or(self.lines)?;
            let l = digit_value(line[hi + 1]).ok_or(self.lines)?;
            self.bytes.push(h << 4 | l);
            end = hi + 2;
        }
        if line[end..ASCII_START].iter().any(|&c| c != b' ')
            || line[ASCII_START..].iter().any(|c| !(0x20..0x7f).contains(c))
        {
            return Err(self.lines);
        }
        self.short = count < ROW_BYTES;
        Ok(())
    }
}

#[derive(Clone, Debug)]
struct HexView {
    path: Option<PathBuf>,
    source: Option<BufferId>,
    /// Check jumps against the full length even when only `loaded` bytes have rows.
    len: u64,
    loaded: u64,
    loading: bool,
    /// A part could not be read: the rows show only the start of the file, which a save would cut.
    incomplete: bool,
    disk: Option<DiskVersion>,
    mode: Option<u32>,
    /// Rows made from unsaved text can differ from the source buffer's disk version.
    from_text: Option<HexSource>,
    pending: Option<(ViewId, Jump)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Jump {
    Byte(u64),
    Location(FileLocation),
}

impl Jump {
    fn ready(self, loaded: u64) -> bool {
        match self {
            Self::Byte(offset) => offset < loaded,
            Self::Location(location) => {
                let row = match location {
                    FileLocation::Point { line, .. } => line,
                    FileLocation::Lines { last, .. } => last,
                };
                u64::from(row) * ROW_BYTES as u64 <= loaded
            }
        }
    }

    fn apply(self, ed: &mut Editor, view: ViewId, buffer: BufferId) {
        match self {
            Self::Byte(at) => go_to(ed, view, buffer, at),
            Self::Location(location) => ned_core::files::location::apply(location, ed, view, buffer),
        }
    }
}

impl HexView {
    fn defer(&mut self, view: ViewId, jump: Jump) -> bool {
        self.pending = (self.loading && !jump.ready(self.loaded)).then_some((view, jump));
        self.pending.is_some()
    }

    fn finish_loading(&mut self, read: u64, failed: bool) -> Option<(ViewId, Jump)> {
        self.loading = false;
        self.incomplete = failed;
        self.len = read;
        self.loaded = read;
        self.pending.take()
    }
}

fn view_of(ed: &Editor, b: BufferId) -> Option<&HexView> {
    ed.buffers.get(b)?.ext.get::<HexView>()
}

fn view_mut(ed: &mut Editor, b: BufferId) -> Option<&mut HexView> {
    ed.buffers.get_mut(b)?.ext.get_mut::<HexView>()
}

fn view_of_file(ed: &Editor, path: &Path) -> Option<BufferId> {
    ed.buffers
        .iter()
        .filter(|(_, b)| {
            b.ext
                .get::<HexView>()
                .is_some_and(|v| v.path.as_deref() == Some(path))
        })
        .max_by_key(|(_, b)| b.modified())
        .map(|(id, _)| id)
}

#[derive(Clone, Debug)]
enum Source {
    File { path: PathBuf, len: u64 },
    Memory(Bytes),
}

/// Bytes to keep and bytes to request. A single extra byte on the last read detects growth.
fn part_lengths(part: u64, remaining: u64) -> (u64, u64) {
    if part < remaining {
        (part, part)
    } else {
        (remaining, remaining.saturating_add(1))
    }
}

impl Source {
    fn len(&self) -> u64 {
        match self {
            Source::File { len, .. } => *len,
            Source::Memory(bytes) => bytes.len() as u64,
        }
    }

    /// If the file system can't read ranges, cache the whole file after the first read.
    async fn read(&mut self, core: &AsyncCx, offset: u64, len: u64) -> Result<Bytes, CmdError> {
        let total = self.len();
        let (len, request) = part_lengths(len, total.saturating_sub(offset));
        let span = |total: usize| {
            let start = usize::try_from(offset).unwrap_or(usize::MAX).min(total);
            start
                ..start
                    .saturating_add(usize::try_from(len).unwrap_or(usize::MAX))
                    .min(total)
        };
        match self {
            Source::Memory(bytes) => Ok(bytes.slice(span(bytes.len()))),
            Source::File { path, .. } => {
                let vfs = core.services().vfs.clone();
                match vfs.read_at(path, offset, request).await {
                    Err(err) if err.kind() == std::io::ErrorKind::Unsupported => {
                        let whole = vfs
                            .read_max(path, total)
                            .await
                            .map_err(|e| unreadable(path, &e))?;
                        let part = whole.slice(span(whole.len()));
                        *self = Source::Memory(whole);
                        Ok(part)
                    }
                    read => {
                        let bytes = read.map_err(|e| unreadable(path, &e))?;
                        if bytes.len() as u64 > len {
                            return Err(CmdError::user("The file grew while it was read"));
                        }
                        Ok(bytes)
                    }
                }
            }
        }
    }
}

fn unreadable(path: &Path, err: &std::io::Error) -> CmdError {
    CmdError::user(format!("Cannot read {}: {err}", shown(path)))
}

async fn rows(
    core: &AsyncCx,
    bytes: Bytes,
    mut read: Option<FileRead>,
) -> Result<(Text, Option<FileRead>), CmdError> {
    let made = core
        .services()
        .cpu
        .run(Prio::Interactive, CancelToken::detached(), move |_| {
            let mut out = String::new();
            if let Some(read) = &mut read {
                read.update(&bytes);
            }
            write_rows(&mut out, 0, &bytes);
            (Text::from(out.as_str()), read)
        });
    Ok(made.await?)
}

struct Opening {
    name: String,
    dir: PathBuf,
    path: Option<PathBuf>,
    source: Option<BufferId>,
    from_text: Option<HexSource>,
    disk: Option<DiskVersion>,
    mode: Option<u32>,
}

async fn open(
    core: &AsyncCx,
    inv: &Invocation,
    opening: Opening,
    mut bytes: Source,
    hash: Option<FileRead>,
    existing: Option<BufferId>,
) -> Result<(BufferId, ViewId), CmdError> {
    let len = bytes.len();
    if len > MAX_BYTES {
        return Err(CmdError::user(format!(
            "{} has {len} bytes: a hex view shows at most {MAX_BYTES}",
            opening.name
        )));
    }
    let first = cancellable(&inv.cancel, bytes.read(core, 0, FIRST_PART)).await??;
    let read = first.len() as u64;
    let (text, mut hash) = rows(core, first, hash).await?;
    inv.cancel.check()?;
    let loading = read < len;
    let mut disk = opening.disk;
    if !loading && let Some(file) = hash.take() {
        disk = Some(file.finish());
    }
    let state = HexView {
        path: opening.path,
        source: opening.source,
        len,
        loaded: read,
        loading,
        incomplete: false,
        disk,
        mode: opening.mode,
        from_text: opening.from_text,
        pending: None,
    };
    let (buffer, shown) = core.update(|cx| {
        let ed = cx.editor();
        let b = if let Some(b) = existing {
            visit::reload_hex(ed, b, text)?;
            b
        } else {
            create(ed, &opening.name, opening.dir, text)
        };
        ed.buffers
            .get_mut(b)
            .ok_or(CmdError::Cancelled)?
            .ext
            .insert(state);
        if existing.is_none() {
            let mode = ned_core::mode::named(ed, MODE)
                .ok_or_else(|| CmdError::user("The hex mode is not defined"))?;
            set_major(cx, b, mode).map_err(|err| CmdError::user(err.to_string()))?;
            look(cx.editor(), b);
        }
        let ed = cx.editor();
        let view = ed.show_buffer(inv.view, b);
        if len > 0 {
            go_to(ed, view, b, 0);
        }
        Ok::<_, CmdError>((b, view))
    })??;
    if loading {
        core.spawn(
            TaskScope::Detached,
            "hex.load",
            load_rest(core.clone(), buffer, bytes, read, len, hash),
        );
    }
    Ok((buffer, shown))
}

fn create(ed: &mut Editor, name: &str, dir: PathBuf, text: Text) -> BufferId {
    let props = BufferProps {
        visibility: Some(Visibility::Listed),
        ..BufferProps::new(Role::Tool, KIND)
    };
    let spec = BufferSpec::new(&format!("{name} (hex)"), BufferKind::Special)
        .with_props(props)
        .in_dir(dir)
        .with_text(text)
        // The offsets number the rows.
        .with_flags(BufferFlags::HEX | BufferFlags::READ_ONLY | BufferFlags::NO_LINE_NUMBERS);
    ed.create_buffer(spec)
}

fn set_point(ed: &mut Editor, view: ViewId, b: BufferId, at: Pos) {
    ed.flush(b);
    if let Some(v) = ed.views.get_mut(view).filter(|v| v.buffer == b) {
        let primary = v.sels.primary_index();
        v.sels.set(primary, Selection::at(at));
    }
}

async fn load_rest(
    core: AsyncCx,
    buffer: BufferId,
    mut bytes: Source,
    mut read: u64,
    len: u64,
    mut hash: Option<FileRead>,
) {
    let ended = loop {
        if read >= len {
            break Ok(());
        }
        match append_part(&core, buffer, &mut bytes, read, &mut hash).await {
            Ok(Some(n)) => read += n,
            Ok(None) => return,
            Err(err) => break Err(err),
        }
    };
    let _ = core.update(|cx| {
        let ed = cx.editor();
        let failed = ended.err().map(|err| err.to_string());
        let pending = view_mut(ed, buffer).and_then(|v| {
            if failed.is_none()
                && let Some(file) = hash
            {
                v.disk = Some(file.finish());
            }
            v.finish_loading(read, failed.is_some())
        });
        if let Some((view, jump)) = pending.filter(|(_, jump)| failed.is_none() || jump.ready(read)) {
            jump.apply(ed, view, buffer);
        }
        if let Some(why) = failed {
            let jump = match pending {
                Some((_, Jump::Byte(at))) => format!("; cannot jump to {at}"),
                _ => String::new(),
            };
            ed.message(format!(
                "{why}: the hex view shows the first {read} bytes only{jump}"
            ));
        }
    });
}

async fn append_part(
    core: &AsyncCx,
    buffer: BufferId,
    bytes: &mut Source,
    offset: u64,
    hash: &mut Option<FileRead>,
) -> Result<Option<u64>, CmdError> {
    let part = bytes.read(core, offset, PART).await?;
    let n = part.len() as u64;
    if n == 0 {
        return Err(CmdError::user("The file got shorter while it was read"));
    }
    let Some((base, version)) = core.read(|r| {
        let b = r.editor().buffers.get(buffer)?;
        Some((b.text().clone(), b.version()))
    })?
    else {
        return Ok(None);
    };
    let mut file = hash.take();
    let (change, file) = core
        .services()
        .cpu
        .run(Prio::Interactive, CancelToken::detached(), move |_| {
            if let Some(file) = &mut file {
                file.update(&part);
            }
            (appended(&base, version, offset, &part), file)
        })
        .await?;
    *hash = file;
    core.update(|cx| {
        if cx.editor().buffers.get(buffer).is_none() {
            return Ok(None);
        }
        let mut tx = cx
            .edit_with(buffer, Origin::Provider, Caps::WRITABLE | Caps::NO_UNDO)
            .map_err(|err| CmdError::user(err.to_string()))?;
        tx.apply_prepared(change)
            .map_err(|err| err.on_stale(|| CmdError::user("The hex view changed while a part was read")))?;
        // A part read from disk is already saved, even while the next one is still coming.
        commit_buffer(cx, buffer);
        if let Some(b) = cx.editor().buffers.get_mut(buffer) {
            b.set_unmodified();
        }
        let loaded = offset + n;
        let pending = view_mut(cx.editor(), buffer).and_then(|v| {
            v.loaded = loaded;
            v.pending.take_if(|(_, jump)| jump.ready(loaded))
        });
        if let Some((view, jump)) = pending {
            jump.apply(cx.editor(), view, buffer);
        }
        Ok(Some(n))
    })?
}

fn appended(base: &Text, version: Version, offset: u64, part: &[u8]) -> PreparedChange {
    let mut rows = String::new();
    write_rows(&mut rows, offset, part);
    let mut changes = ChangeSet::builder(base.len());
    changes.insert(base.len(), &rows);
    let changes = changes.build();
    let inverse = changes.invert(base);
    PreparedChange {
        base: version,
        changes,
        inverse,
        result: base.appended(&Text::from(rows.as_str())),
    }
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map_or_else(|| path.to_string_lossy(), |n| n.to_string_lossy())
        .into_owned()
}

async fn open_file(
    core: &AsyncCx,
    inv: &Invocation,
    path: PathBuf,
    source: Option<Asked>,
) -> Result<(BufferId, ViewId), CmdError> {
    let existing = core.read(|r| view_of_file(r.editor(), &path))?;
    // A save can change both the path and the disk version.
    let (previous, _turn) = if let Some(b) = existing {
        let turn = ned_core::files::save::save_turn(core, b, &inv.cancel).await?;
        let (keep, disk) = core
            .update(|cx| {
                let ed = cx.editor();
                ed.flush(b);
                let buffer = ed.buffers.get(b)?;
                let old = buffer
                    .ext
                    .get::<HexView>()
                    .filter(|v| v.path.as_ref() == Some(&path))?;
                let complete_file = !old.incomplete && old.from_text.is_none();
                let disk = old.disk.as_ref().filter(|_| complete_file);
                Some((old.loading || buffer.modified(), disk.cloned()))
            })?
            .ok_or(CmdError::Cancelled)?;
        if keep {
            return Ok((b, core.update(|cx| cx.editor().show_buffer(inv.view, b))?));
        }
        (disk, Some(turn))
    } else {
        (None, None)
    };
    let source = match source {
        Some(asked) if asked.unsaved => return open_text(core, inv, asked, existing).await,
        other => other,
    };
    let stat = match cancellable(&inv.cancel, core.services().vfs.stat(&path)).await? {
        Ok(stat) => stat,
        Err(err) => {
            if err.kind() == std::io::ErrorKind::NotFound
                && let Some(asked) = source
                && !asked.raw
            {
                return open_text(core, inv, asked, existing).await;
            }
            return Err(unreadable(&path, &err));
        }
    };
    if stat.kind == FileKind::Dir {
        return Err(CmdError::user(format!("{} is a directory", shown(&path))));
    }
    let mut bytes = Source::File {
        path: path.clone(),
        len: stat.len,
    };
    if let (Some(b), Some(disk)) = (existing, previous)
        && disk.stat() == Some(&stat)
        && file_version(core, &mut bytes, stat.clone(), &inv.cancel).await? == disk
    {
        return Ok((b, core.update(|cx| cx.editor().show_buffer(inv.view, b))?));
    }
    let opening = Opening {
        name: file_name(&path),
        dir: path.parent().map(Path::to_path_buf).unwrap_or_default(),
        path: Some(path),
        source: source.map(|_| inv.buffer),
        from_text: None,
        disk: None,
        mode: Some(stat.mode),
    };
    open(
        core,
        inv,
        opening,
        bytes,
        Some(DiskVersion::reading(stat)),
        existing,
    )
    .await
}

fn find_file(core: AsyncCx, inv: Invocation, args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let path = match args.get(0) {
            Some(ArgValue::Path(p)) if !p.as_os_str().is_empty() => p.as_path(),
            Some(ArgValue::Text(t)) if !t.is_empty() => Path::new(&**t),
            _ => return Err(CmdError::user("No file name given")),
        };
        let path = crate::file::absolute(&core, &inv, path)?;
        let (path, location) = ned_core::files::location::resolve(&core, &path, &inv.cancel).await?;
        let (buffer, view) = open_file(&core, &inv, path.to_owned(), None).await?;
        if let Some(location) = location {
            core.update(|cx| {
                let ed = cx.editor();
                let jump = Jump::Location(location);
                if !view_mut(ed, buffer).is_some_and(|v| v.defer(view, jump)) {
                    jump.apply(ed, view, buffer);
                }
            })?;
        }
        Ok(())
    })
}

struct Asked {
    /// A change of encoding alone can make the disk bytes stale.
    unsaved: bool,
    /// A raw view needs the file itself. Its octal escapes can also be literal text.
    raw: bool,
    opening: Opening,
    text: Text,
    form: FileForm,
}

fn mode(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let asked = core.update(|cx| {
            cx.editor().flush(inv.buffer);
            asked(cx.editor(), &inv)
        })??;
        match asked.opening.path.clone() {
            Some(path) => open_file(&core, &inv, path, Some(asked)).await.map(drop),
            None => open_text(&core, &inv, asked, None).await.map(drop),
        }
    })
}

async fn open_text(
    core: &AsyncCx,
    inv: &Invocation,
    asked: Asked,
    existing: Option<BufferId>,
) -> Result<(BufferId, ViewId), CmdError> {
    let bytes = core
        .services()
        .cpu
        .run(Prio::Interactive, inv.cancel.clone(), move |_| {
            encode(&asked.text, &asked.form.written_meta())
        })
        .await?
        .map_err(|err| CmdError::user(format!("The buffer's text cannot be written: {err}")))?;
    open(core, inv, asked.opening, Source::Memory(bytes), None, existing).await
}

fn asked(ed: &Editor, inv: &Invocation) -> Result<Asked, CmdError> {
    let b = ed
        .buffers
        .get(inv.buffer)
        .ok_or_else(|| CmdError::user("No buffer"))?;
    if b.ext.get::<HexView>().is_some() {
        return Err(CmdError::user(
            "This is a hex view: hex.exit shows the buffer it came from",
        ));
    }
    let path = b.file.as_ref().map(|f| f.path.clone());
    if path.is_none() {
        check_encoding(b)?;
    }
    let state = sync::state(ed, inv.buffer);
    let raw = state.is_some_and(sync::FileSync::is_raw);
    Ok(Asked {
        unsaved: !raw && b.unsaved_file(),
        raw,
        opening: Opening {
            name: b.name().to_string(),
            dir: b.dir.clone(),
            path,
            source: Some(inv.buffer),
            from_text: HexSource::of(b),
            disk: state.and_then(DiskVersion::synced),
            mode: source_mode(b),
        },
        text: b.text().clone(),
        form: b.form(),
    })
}

fn exit(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let path = core.update(|cx| {
            let ed = cx.editor();
            let v = view_of(ed, inv.buffer).ok_or_else(not_a_view)?;
            let back = v.source.filter(|s| ed.buffers.get(*s).is_some());
            let path = v.path.clone();
            match (back, path) {
                (Some(back), _) => {
                    ed.show_buffer(inv.view, back);
                    Ok(None)
                }
                (None, Some(path)) => Ok(Some(path)),
                (None, None) => Err(CmdError::user(
                    "This hex view has no buffer or file to go back to",
                )),
            }
        })??;
        match path {
            Some(path) => visit::find(&core, inv.view, &path, &inv.cancel).await.map(drop),
            None => Ok(()),
        }
    })
}

fn ready(ed: &Editor, b: BufferId) -> Result<&HexView, CmdError> {
    let v = view_of(ed, b).ok_or_else(not_a_view)?;
    if v.loading {
        let name = ed
            .buffers
            .get(b)
            .map(|b| Arc::clone(b.name()))
            .unwrap_or_default();
        return Err(CmdError::user(format!("{name} is loading")));
    }
    Ok(v)
}

fn not_a_view() -> CmdError {
    CmdError::user("Not in a hex view (hex.find_file, hex.mode)")
}

fn self_insert(cx: &mut Cx<'_>, inv: &Invocation, args: &Args) -> CmdResult {
    let Some(ArgValue::Text(typed)) = args.get(0) else {
        return Err(CmdError::user("hex.self_insert runs from a printable key"));
    };
    let ed = cx.editor();
    // The hex printable slot can receive digits even when letters run commands.
    if modal::current(ed, inv.buffer)
        .and_then(|state| ed.reg.states.get(state))
        .is_some_and(|state| state.kind == StateKind::Command)
    {
        return Ok(());
    }
    ed.flush(inv.buffer);
    let total = ready(ed, inv.buffer)?.len;
    let sels = ed
        .views
        .get(inv.view)
        .filter(|v| v.buffer == inv.buffer)
        .map(|v| &v.sels)
        .ok_or_else(|| CmdError::user("No window"))?;
    let primary = sels.primary_index();
    let text = ed.buffers.get(inv.buffer).ok_or_else(not_a_view)?.text();
    let mut next = Vec::with_capacity(sels.len());
    let mut columns = BTreeMap::new();
    let broken = || CmdError::user("This row of bytes is broken: the view cannot be edited");
    // Validate every cursor before writing. Two nibbles can address the same byte.
    for sel in sels.as_slice() {
        let (row, cell) = cell_of(sel.head, total)
            .ok_or_else(|| CmdError::user("Not on a byte: type in the hex or the ASCII column"))?;
        let byte = cell.byte();
        let hex = position(row, Cell::Nibble { byte, low: false });
        let ascii = position(row, Cell::Ascii { byte });
        let old = text
            .get_slice(hex..hex + 2)
            .and_then(|digits| u8::from_str_radix(&digits.to_cow(), 16).ok())
            .ok_or_else(broken)?;
        text.get_slice(ascii..ascii + 1).ok_or_else(broken)?;
        let value = typed_byte(cell, columns.get(&hex).copied().unwrap_or(old), typed)?;
        columns.insert(hex, value);
        columns.insert(ascii, value);
        next.push(Selection::at(cell.next(row, total)));
    }
    // Coalesce touching cells, then apply disjoint edits backwards so selections map only once.
    let mut edits = ChangeSet::builder(text.len());
    let mut digits = String::with_capacity(2);
    for (at, value) in columns {
        digits.clear();
        if at % ROW_LEN < ASCII_START {
            push_pair(&mut digits, value);
        } else {
            digits.push(shown_char(value));
        }
        edits.replace(at..at + digits.len(), &digits);
    }
    let mut tx = cx
        .edit_with(inv.buffer, Origin::User, Caps::WRITABLE)
        .map_err(|err| CmdError::user(err.to_string()))?;
    for edit in edits.build().edits().iter().rev() {
        tx.replace(edit.at.clone(), &edit.text)
            .map_err(|err| CmdError::user(err.to_string()))?;
    }
    let ed = cx.editor();
    ed.flush(inv.buffer);
    ed.views[inv.view]
        .sels
        .assign(&next, primary, ned_text::RegionState::Inactive, false);
    Ok(())
}

fn typed_byte(cell: Cell, old: u8, typed: &str) -> Result<u8, CmdError> {
    let mut chars = typed.chars();
    let (Some(c), None) = (chars.next(), chars.next()) else {
        return Err(CmdError::user("Type one character at a time"));
    };
    match cell {
        Cell::Nibble { low, .. } => {
            let d = c
                .to_digit(16)
                .and_then(|d| u8::try_from(d).ok())
                .ok_or_else(|| CmdError::user(format!("{c} is no hex digit: type 0-9 or a-f")))?;
            Ok(if low { old & 0xf0 | d } else { d << 4 | old & 0x0f })
        }
        Cell::Ascii { .. } => u8::try_from(u32::from(c))
            .ok()
            .filter(u8::is_ascii)
            .ok_or_else(|| {
                CmdError::user(format!(
                    "{c} is no ASCII character: type its bytes in the hex columns"
                ))
            }),
    }
}

fn waiting_to_save(core: &AsyncCx) -> Result<RunningActivity, CmdError> {
    RunningActivity::begin(core, "save", "Waiting to save hex bytes".into())
}

/// Resolve a Save As name before waiting for an earlier save.
pub(crate) fn write_path(ed: &Editor, id: BufferId, path: &Path) -> Option<PathBuf> {
    let b = ed.buffers.get(id)?;
    let view = b.ext.get::<HexView>()?;
    Some(ned_core::files::save::resolve_write_path(
        b,
        path,
        view.path.as_deref(),
    ))
}

pub(crate) fn save(
    core: AsyncCx,
    inv: Invocation,
    to: Option<PathBuf>,
) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let save_turn = waiting_to_save(&core)?
            .wait(
                &inv,
                ned_core::files::save::save_turn(&core, inv.buffer, &inv.cancel),
            )
            .await??;
        let (path, disk, mode, len, text, version, origin) = core.update(|cx| {
            commit_buffer(cx, inv.buffer);
            let ed = cx.editor();
            let v = ready(ed, inv.buffer)?;
            if v.incomplete {
                return Err(CmdError::user(
                    "This view shows the start of its file only: saving it would cut the file",
                ));
            }
            let b = ed.buffers.get(inv.buffer).ok_or_else(not_a_view)?;
            Ok((
                v.path.clone(),
                v.disk.clone(),
                v.mode,
                v.len,
                b.text().clone(),
                b.version(),
                v.from_text.clone(),
            ))
        })??;
        let save_as = to.is_some();
        let (path, other) = match (to, path) {
            (Some(to), current) => {
                let other = current.as_ref() != Some(&to);
                (to, other)
            }
            (None, Some(path)) => (path, false),
            (None, None) => (ask_path(&core, &inv).await?, true),
        };
        let interrupt = core.keep_interruptible(&inv.cancel);
        let stat = check_destination(&core, &path).await?;
        let now = destination_version(&core, &path, stat, &inv).await?;
        let origin = origin.filter(|_| !save_as && disk == now);
        let source = if other { None } else { disk.as_ref() };
        let target = WriteTarget::confirm_version(&core, &path, source, now, Asker::of(&inv), || {
            if other {
                format!("File {} exists; overwrite?", shown(&path))
            } else {
                format!(
                    "{} changed on disk since the hex view read it; save anyway? ",
                    shown(&path)
                )
            }
        })
        .await?
        .ok_or_else(|| CmdError::user("Not saved: the file on disk stays as it is"))?;
        let bytes = core
            .services()
            .cpu
            .run(Prio::Interactive, inv.cancel.clone(), move |_| {
                let bytes = parse_chunks(text.chunks(0..text.len()), text.len())?;
                if bytes.len() as u64 != len {
                    return Err(bytes.len().min(len as usize) / ROW_BYTES + 1);
                }
                Ok(bytes)
            })
            .await?
            .map_err(|line| {
                CmdError::user(format!("Line {line} is no row of bytes: the view was not saved"))
            })?;
        let n = bytes.len();
        let data = Bytes::from(bytes);
        let replace_protected =
            target.stat().is_some() && confirm_write_protected(&core, &path, &inv.cancel).await?;
        let (turn, mut request) = target.lock(&core, &inv.cancel).await?;
        request.replace_protected = replace_protected;
        if other {
            request.new_file_most = mode;
        }
        drop(interrupt);
        inv.cancel.check()?;
        // Mark the view saved before waking a waiting exit so it won't prompt for these bytes.
        let (task, b) = (core.clone(), inv.buffer);
        uncut(&core, async move {
            let _save_turn = save_turn;
            let file = write_hex(&task, &path, turn, data, request, origin).await?;
            task.update(|cx| saved(cx, b, (&path, DiskVersion::written(&file)), version, n, save_as))?;
            Ok(())
        })
        .await?
    })
}

async fn check_destination(core: &AsyncCx, path: &Path) -> Result<Option<Stat>, CmdError> {
    ned_platform::fs::if_present(core.services().vfs.stat(path).await)
        .map_err(|err| CmdError::user(format!("Cannot check {}: {err}", shown(path))))
}

/// Read in parts as on open. The local writer checks this hash again at publication.
async fn destination_version(
    core: &AsyncCx,
    path: &Path,
    stat: Option<Stat>,
    inv: &Invocation,
) -> Result<Option<DiskVersion>, CmdError> {
    let Some(stat) = stat else { return Ok(None) };
    let len = stat.len;
    let mut source = Source::File {
        path: path.to_owned(),
        len,
    };
    let version = file_version(core, &mut source, stat, &inv.cancel);
    waiting_to_save(core)?.wait(inv, version).await?.map(Some)
}

/// Compare the bytes even when the file has the same size and modification time.
async fn file_version(
    core: &AsyncCx,
    source: &mut Source,
    stat: Stat,
    cancel: &CancelToken,
) -> Result<DiskVersion, CmdError> {
    let len = stat.len;
    let mut hash = DiskVersion::reading(stat);
    let mut read = 0;
    while read < len {
        let part = cancellable(cancel, source.read(core, read, PART)).await??;
        if part.is_empty() {
            return Err(CmdError::user("The file got shorter while it was read"));
        }
        read += part.len() as u64;
        hash = core
            .services()
            .cpu
            .run(Prio::Interactive, cancel.clone(), move |_| {
                hash.update(&part);
                hash
            })
            .await?;
    }
    Ok(hash.finish())
}

async fn ask_path(core: &AsyncCx, inv: &Invocation) -> Result<PathBuf, CmdError> {
    let spec = ArgSpec::File {
        prompt: Arc::from("Write bytes to file: "),
        must_exist: false,
        dir_only: false,
    };
    match ask(core, Asker::of(inv), &spec, None).await? {
        ArgValue::Path(p) if !p.as_os_str().is_empty() => Ok(p),
        ArgValue::Text(t) if !t.is_empty() => Ok(PathBuf::from(&*t)),
        _ => Err(CmdError::user("No file name given")),
    }
}

/// Mark only the version written so edits made during the save stay unsaved.
fn saved(
    cx: &mut Cx<'_>,
    b: BufferId,
    (path, disk): (&Path, DiskVersion),
    version: Version,
    n: usize,
    save_as: bool,
) {
    commit_buffer(cx, b);
    let ed = cx.editor();
    if let Some(buffer) = ed.buffers.get_mut(b) {
        buffer.mark_saved(version);
        if let Some(v) = buffer.ext.get_mut::<HexView>() {
            v.mode = disk.stat().map(|s| s.mode).or(v.mode);
            v.disk = Some(disk);
            v.from_text = None;
            let renamed = save_as && v.path.as_deref() != Some(path);
            v.path = Some(path.to_path_buf());
            if renamed {
                v.source = None;
                buffer.dir = path.parent().map(Path::to_path_buf).unwrap_or_default();
                ed.buffers.rename(b, &format!("{} (hex)", file_name(path)));
            }
        }
    }
    ed.message(format!("Wrote {} ({n} bytes)", shown(path)));
}

fn steps(inv: &Invocation) -> usize {
    usize::try_from(inv.prefix.numeric().max(1)).unwrap_or(1)
}

/// Ordinary undo and redo reject the read-only buffer that protects the row layout.
fn undo(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let chained = inv
        .last
        .and_then(|last| cx.editor().reg.commands.get(last))
        .is_some_and(|d| d.flags.contains(CmdFlags::UNDO));
    ready(cx.editor(), inv.buffer)?;
    cx.editor().flush(inv.buffer);
    ned_core::edit::commit::undo(cx, inv.view, steps(inv), chained)
}

fn redo(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    ready(cx.editor(), inv.buffer)?;
    cx.editor().flush(inv.buffer);
    ned_core::edit::commit::redo(cx, inv.view, steps(inv))
}

fn goto_offset(cx: &mut Cx<'_>, inv: &Invocation, args: &Args) -> CmdResult {
    let Some(ArgValue::Text(typed)) = args.get(0) else {
        return Err(CmdError::user("No offset given"));
    };
    let offset = parse_offset(typed).ok_or_else(|| CmdError::user(format!("{typed} is no offset")))?;
    let ed = cx.editor();
    let total = view_of(ed, inv.buffer).ok_or_else(not_a_view)?.len;
    if offset >= total {
        return Err(CmdError::user(format!(
            "Past the last byte: the view holds {total}"
        )));
    }
    if view_mut(ed, inv.buffer).is_some_and(|v| v.defer(inv.view, Jump::Byte(offset))) {
        let name = ed
            .buffers
            .get(inv.buffer)
            .map(|b| Arc::clone(b.name()))
            .unwrap_or_default();
        ed.message(format!(
            "{name} is loading: point goes to {offset:#x} once it is in"
        ));
    } else {
        go_to(ed, inv.view, inv.buffer, offset);
    }
    Ok(())
}

fn byte_position(offset: u64) -> Pos {
    let byte = usize::try_from(offset % ROW_BYTES as u64).unwrap_or(0);
    position(offset / ROW_BYTES as u64, Cell::Nibble { byte, low: false })
}

fn go_to(ed: &mut Editor, view: ViewId, b: BufferId, offset: u64) {
    set_point(ed, view, b, byte_position(offset));
}

fn parse_offset(typed: &str) -> Option<u64> {
    let typed = typed.trim();
    let hex = typed
        .strip_prefix("0x")
        .or_else(|| typed.strip_prefix("0X"))
        .or_else(|| typed.strip_suffix('h'))
        .or_else(|| typed.strip_suffix('H'));
    match hex {
        Some(hex) => u64::from_str_radix(hex, 16).ok(),
        None => typed.parse().ok(),
    }
}

#[derive(Debug)]
struct HexLook {
    offset: FaceId,
    ascii: FaceId,
    epoch: AtomicU64,
}

impl LineLook for HexLook {
    fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::Relaxed)
    }

    fn line(&self, sight: &LineSight<'_>, line: u32, f: &mut dyn FnMut(Decoration)) {
        let range = sight.text.line_range(line);
        let len = range.end - range.start;
        if len <= ASCII_START {
            return;
        }
        let at = |cols: Range<usize>| range.start + cols.start..range.start + cols.end.min(len);
        f(paint(at(0..HEX_START - 1), self.offset));
        f(paint(at(ASCII_START..len), self.ascii));
    }
}

fn paint(range: Range<Pos>, face: FaceId) -> Decoration {
    Decoration {
        range,
        kind: DecorKind::Highlight { face },
        priority: 0,
        scope: DecorScope::Buffer,
        gravity: (Gravity::Left, Gravity::Right),
        evaporate: false,
        data: None,
    }
}

#[derive(Clone, Debug)]
struct Shared(Arc<HexLook>);

fn look(ed: &mut Editor, b: BufferId) {
    let Some(Shared(look)) = ed.ext.get::<Shared>().cloned() else {
        return;
    };
    if let Some(buffer) = ed.buffers.get_mut(b) {
        buffer.ext.insert(LineLookSlot(look));
    }
}

fn unsaved(ed: &Editor) -> Vec<Arc<str>> {
    ed.buffers
        .iter()
        .filter(|(_, b)| b.is_hex() && b.unsaved_file())
        .map(|(_, b)| Arc::clone(b.name()))
        .collect()
}

/// Hex views visit no file, so the usual exit prompt skips them.
struct ExitQuery;

impl ExitQuery {
    async fn ask(core: AsyncCx, cancel: CancelToken) -> Result<Value, ScriptError> {
        let names = core
            .read(|r| unsaved(r.editor()))
            .map_err(|_| ScriptError::Cancelled)?;
        if names.is_empty() {
            return Ok(Value::Bool(true));
        }
        let asker = Asker::for_task(&core, cancel)
            .map_err(|_| ScriptError::Cancelled)?
            .ok_or(ScriptError::Cancelled)?;
        let views = if names.len() == 1 {
            "hex view has"
        } else {
            "hex views have"
        };
        let spec = ArgSpec::YesNo {
            prompt: Arc::from(format!(
                "{} {views} unsaved bytes ({}); exit anyway? ",
                names.len(),
                names.join(", ")
            )),
        };
        match ask(&core, asker, &spec, None).await {
            Ok(ArgValue::Bool(yes)) => Ok(Value::Bool(yes)),
            Ok(_) => Ok(Value::Bool(false)),
            Err(CmdError::Quit) => Err(CmdError::Quit.into_script(core.interrupt_key())),
            Err(_) => Err(ScriptError::Cancelled),
        }
    }
}

impl ScriptFn for ExitQuery {
    fn call(&self, core: &AsyncCx, _args: Vec<Value>) -> Result<Value, ScriptError> {
        let quiet = core
            .read(|r| unsaved(r.editor()).is_empty())
            .map_err(|_| ScriptError::Cancelled)?;
        Ok(Value::Bool(quiet))
    }

    fn start(&self, core: &AsyncCx, _args: Vec<Value>, cancel: CancelToken) -> ScriptTask {
        Box::pin(ExitQuery::ask(core.clone(), cancel))
    }

    fn origin(&self) -> SourceLoc {
        SourceLoc::of(std::panic::Location::caller())
    }
}

fn commands() -> [CommandDef; 8] {
    [
        CommandDef::anywhere(
            "hex.find_file",
            "Visit the prompted file as its bytes in a hex view: offsets, hex and ASCII columns, 16 bytes a \
             row.\nUse `PATH:N` for line N, `PATH:N:C` for column C, or `PATH:N-M` to select whole lines.",
            Handler::Async(find_file),
        )
        .with_args([ArgSpec::VisitFile {
            prompt: Arc::from("Find file in hex: "),
            must_exist: true,
        }]),
        CommandDef::anywhere(
            "hex.mode",
            "Show the buffer's bytes in a hex view: its file as saved, or its unsaved text in its encoding.",
            Handler::Async(mode),
        ),
        CommandDef::at(
            StaticPlace::Modes(&["hex"]),
            "hex.exit",
            "In a hex view (`hex.find_file`, `hex.mode`): show the buffer it came from again, or visit its \
             file.",
            Handler::Async(exit),
        ),
        CommandDef::at(
            StaticPlace::Internal,
            "hex.self_insert",
            "In a hex view (`hex.find_file`, `hex.mode`): the typed hex digit replaces the half byte at point, \
             or the typed character the byte in the ASCII column; point moves to the next one.",
            Handler::Sync(self_insert),
        ),
        CommandDef::at(
            StaticPlace::Modes(&["hex"]),
            "hex.save",
            "In a hex view (`hex.find_file`, `hex.mode`): write the bytes the rows show into the view's file.",
            Handler::Async(|core, inv, _| save(core, inv, None)),
        ),
        CommandDef::at(
            StaticPlace::Modes(&["hex"]),
            "hex.undo",
            "In a hex view (`hex.find_file`, `hex.mode`): take the last typed bytes back, N groups of them; \
             repeated, further (`undo`).",
            Handler::Sync(undo),
        )
        .with_flags(CmdFlags::UNDO),
        CommandDef::at(
            StaticPlace::Modes(&["hex"]),
            "hex.redo",
            "In a hex view (`hex.find_file`, `hex.mode`): type again the bytes the last undos took back.",
            Handler::Sync(redo),
        )
        .with_flags(CmdFlags::UNDO),
        CommandDef::at(
            StaticPlace::Modes(&["hex"]),
            "hex.goto_offset",
            "In a hex view (`hex.find_file`, `hex.mode`): move to the byte at the prompted offset, hex as \
             `0x1f` or decimal.",
            Handler::Sync(goto_offset),
        )
        .with_args([ArgSpec::Text {
            prompt: Arc::from("Go to offset: "),
            history: Some(Arc::from("hex-offset")),
            initial: Initial::Empty,
        }]),
    ]
}

fn truncated(reg: &mut Registrar<'_>) -> Vec<(ned_base::OptionId, Value)> {
    let name = ned_core::view::view::TRUNCATE_LINES.name;
    reg.editor()
        .reg
        .options
        .id(name)
        .map(|id| (id, Value::Bool(true)))
        .into_iter()
        .collect()
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let owner = reg.unit();
    let options = truncated(reg);
    reg.mode(ModeDef {
        id: ModeId(0),
        name: Arc::from(MODE),
        kind: ModeKind::Major,
        parent: None,
        extra_parents: SmallVec::new(),
        lighter: Some(Arc::from("Hex")),
        keymap: ned_base::KeymapId(0),
        options,
        detect: Detect::default(),
        language: None,
        initial_state: None,
        setup: None,
        teardown: None,
        globalize: None,
        owner,
        doc: Arc::from(
            "A file's bytes as rows of offsets, hex and ASCII columns: typing replaces bytes, \
             `hex.save` writes them.",
        ),
    })?;
    let offset = reg.face("hexl-address-region", palette_face(Some("quartz0"), None));
    let ascii = reg.face("hexl-ascii-region", palette_face(Some("fg-muted"), None));
    reg.extension(Shared(Arc::new(HexLook {
        offset,
        ascii,
        epoch: AtomicU64::new(0),
    })));
    reg.buffer_kind(BufferKindDef {
        name: Arc::from(KIND),
        kill_query: None,
    });
    for def in commands() {
        reg.command(def)?;
    }
    reg.on(Subscription {
        id: SubId::default(),
        kind: EventKind::ExitQuery,
        priority: 0,
        scope: Scope::Global,
        once: false,
        is_async: true,
        callback: Callback::Script(Rc::new(ExitQuery)),
        owner,
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_short_read_replaces_the_advertised_jump_limit() {
        let mut view = HexView {
            path: None,
            source: None,
            len: 1024,
            loaded: 16,
            loading: true,
            incomplete: false,
            disk: None,
            mode: None,
            from_text: None,
            pending: Some((ViewId::default(), Jump::Byte(900))),
        };
        assert!(!view.defer(ViewId::default(), Jump::Byte(8)));
        assert!(view.pending.is_none());
        assert!(view.defer(ViewId::default(), Jump::Byte(900)));
        assert_eq!(
            view.finish_loading(17, true),
            Some((ViewId::default(), Jump::Byte(900)))
        );
        assert!(view.incomplete && !view.loading);
        assert_eq!(view.len, 17);
        assert!(view.pending.is_none());
    }

    fn rows_of(start: u64, bytes: &[u8]) -> String {
        let mut out = String::new();
        write_rows(&mut out, start, bytes);
        out
    }

    #[test]
    fn damaged_rows_are_rejected_even_when_the_byte_count_matches() {
        let rows = rows_of(0, &[b'a'; 19]);
        for (at, line) in [(14, 1), (ASCII_START - 1, 1), (ROW_LEN + 7, 2), (ROW_LEN + 20, 2)] {
            let mut damaged = rows.clone();
            damaged.replace_range(at..at + 1, "1");
            assert_eq!(parse_rows(&damaged), Err(line), "column at {at}");
        }
        assert_eq!(parse_rows(&rows.replace('\n', "\r\n")), Err(1));
        assert_eq!(parse_rows(rows.trim_end()), Err(2));
        assert_eq!(parse_rows(&rows.replace("aaa\n", "aa\n")), Err(1));
    }

    #[test]
    fn rows_cut_between_chunks_parse_as_one() {
        let bytes: Vec<u8> = (0..=255).collect();
        let rows = rows_of(0, &bytes);
        for cut in [1, 9, ROW_LEN - 1, ROW_LEN, ROW_LEN + 30, rows.len() - 1] {
            let (a, b) = rows.split_at(cut);
            assert_eq!(
                parse_chunks([a, b], rows.len()),
                Ok(bytes.clone()),
                "cut at {cut}"
            );
        }
        let broken = rows.replacen("00000010: ", "00000010? ", 1);
        let (a, b) = broken.split_at(ROW_LEN + 3);
        assert_eq!(parse_chunks([a, b], broken.len()), Err(2));
    }
}
