// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Each archive has one listing buffer. Marks belong to the current directory.
//! Renders run one at a time and only visible rows and their margins get decorations.

use std::borrow::Cow;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, CancelToken, Cancelled, FaceId, ItemKey, Pos, Prio, SubId, UnitId, ViewId};
use ned_core::buffer::kind::{BufferProps, Role, Visibility};
use ned_core::buffer::lifecycle::{OwnText, PLAIN};
use ned_core::buffer::provider::{BufferProvider, Refresh};
use ned_core::buffer::{BufferFlags, BufferKind, BufferSpec};
use ned_core::command::dispatch::{CommandEnd, PostInvocationHook};
use ned_core::command::{ArgSpec, ArgValue, Args, CmdResult, Invocation};
use ned_core::event::bus::{Scope, Subscription};
use ned_core::event::kinds::EventKind;
use ned_core::files::encoding::{FileForm, decode, raw_view};
use ned_core::files::visit::{abbreviate, abbreviate_dir};
use ned_core::list::{self, Item, ItemFlags, ItemKind, ListBehavior, Visit, provider};
use ned_core::mode::activate::set_major_for_display;
use ned_core::mode::detect::detect;
use ned_core::prompt::{Asker, ask, ask_file_in};
use ned_core::redisplay::HeaderLine;
use ned_core::redisplay::modeline::RunningActivity;
use ned_core::runtime::TaskScope;
use ned_core::runtime::services::local_zone;
use ned_core::section::keyed::keyed_doc;
use ned_core::section::{KeepWindowStarts, KeyedBlock, render_doc};
use ned_core::value::{Callback, Handle, Value};
use ned_core::{AsyncCx, CmdError, Cx, Editor};
use ned_platform::fs::FileType;
use ned_text::{CursorRel, DecorKind, Decoration, Selection, Side, StyledText, Text, TextMeta};
use rustc_hash::{FxHashMap, FxHashSet, FxHasher};

use super::index::{Format, Index, Member, parent_of};
use super::member::{self, Directory, Extract, ReadError, Reserved};
use crate::browse::collapse::{self, NameFaces, chain_text};
use crate::buffer::{HEADER_KEY, Spot, Tag, entry_at, face, tag_of};
use crate::listing::{self, Entry, Listed, Sort};
use crate::listing_format::{LsEntry, Now, Stamp};
use crate::look;
use crate::ops::TARGET_HISTORY;

pub const ARCHIVE_MODE: &str = "archive";

pub const KIND: &str = "archive";

pub(crate) const COLLAPSE: &str = "archive.collapse";

const MAX_CHAIN: usize = 64;

/// Decorate extra lines so short scrolls reveal them already drawn.
const MARGIN: u32 = 64;

const MAX_LINKS: usize = 8;

const RAW_PART: usize = 64 << 10;

#[derive(Debug)]
pub(crate) struct Listing {
    pub archive: PathBuf,
    pub format: Format,
    pub index: Arc<Index>,
    /// The directory listed (`""` the top one).
    pub dir: String,
    pub sort: Sort,
    pub marks: Arc<FxHashMap<Arc<str>, char>>,
    pub listed: Arc<Listed>,
    dirs: usize,
    /// (Render in progress, another requested).
    rendering: (bool, bool),
    /// Where to place point once the next render finishes.
    spot: Option<(ViewId, Option<Arc<str>>)>,
}

impl Listing {
    fn prefix(&self) -> String {
        if self.dir.is_empty() {
            String::new()
        } else {
            format!("{}/", self.dir)
        }
    }
}

pub(crate) fn state(ed: &Editor, buf: BufferId) -> Option<&Listing> {
    ed.buffers.get(buf)?.ext.get::<Listing>()
}

fn state_mut(ed: &mut Editor, buf: BufferId) -> Option<&mut Listing> {
    ed.buffers.get_mut(buf)?.ext.get_mut::<Listing>()
}

fn not_a_listing() -> CmdError {
    CmdError::user("Not in an archive listing (an archive visited from a directory listing)")
}

fn find(ed: &Editor, path: &Path) -> Option<BufferId> {
    ed.buffers
        .iter()
        .find(|(_, b)| b.ext.get::<Listing>().is_some_and(|l| l.archive == path))
        .map(|(id, _)| id)
}

async fn list_dir(
    core: &AsyncCx,
    archive: &Path,
    index: Arc<Index>,
    dir: String,
    sort: Sort,
) -> Result<(Arc<Listed>, usize), CmdError> {
    let cpu = core.services().cpu.clone();
    let zone = local_zone(&cpu).await;
    let archive = archive.to_path_buf();
    let listed = cpu.run(Prio::Interactive, CancelToken::detached(), move |_| {
        let entries: Vec<Entry> = index.children(&dir).map(|m| entry_of(&archive, m)).collect();
        let dirs = entries.iter().filter(|e| e.is_dir).count();
        let now = Now {
            now: listing::now(),
            zone,
            windows_zone: None,
        };
        (Arc::new(Listed::new(entries, sort, now)), dirs)
    });
    Ok(listed.await?)
}

fn entry_of(archive: &Path, member: &Member) -> Entry {
    let name = member.name().to_owned();
    Entry {
        key: Arc::from(name.as_str()),
        path: archive.join(&member.path),
        id: None,
        entry_time: None,
        ls: LsEntry {
            name,
            kind: member.kind,
            mode: member.mode,
            owner: member.owner.clone(),
            uid: Some(member.uid),
            group: member.group.clone(),
            gid: Some(member.gid),
            size: member.size,
            rdev: None,
            mtime: Some(Stamp {
                secs: member.mtime,
                nanos: 0,
            }),
            link: member.link.clone(),
            windows: None,
        },
        is_dir: member.is_dir(),
        broken: false,
        depth: 0,
    }
}

/// Returns the listing and whether it was newly created.
pub async fn visit_in(
    core: &AsyncCx,
    path: &Path,
    format: Format,
    view: Option<ViewId>,
) -> Result<(BufferId, bool), ReadError> {
    let open = core.update(|cx| {
        let ed = cx.editor();
        let buf = find(ed, path)?;
        if let Some(view) = view {
            ed.show_buffer(view, buf);
        }
        Some((buf, state(ed, buf)?.index.disk))
    })?;
    let cancel = core.work_cancel().unwrap_or_else(CancelToken::detached);
    if let Some((buf, disk)) = open {
        let now = ned_core::command::cancellable(&cancel, member::disk_stamp(core, path)).await?;
        if now != disk {
            reread(core, buf, &cancel).await?;
        }
        return Ok((buf, false));
    }
    let index = Arc::new(member::read_index(core, path, format, &cancel).await?);
    let (listed, dirs) = list_dir(core, path, Arc::clone(&index), String::new(), Sort::Name).await?;
    cancel.check()?;
    let path = path.to_path_buf();
    let buf = core.update(move |cx| {
        let buf = create(cx, path, format, index, (listed, dirs))?;
        let view = view.map(|view| cx.editor().show_buffer(view, buf));
        ask_render(cx, buf, view.map(|view| (view, None)));
        Ok::<_, CmdError>(buf)
    })??;
    Ok((buf, true))
}

/// The file visitor already covers its call to visit_in. List clicks have a task but no invocation.
async fn opening<T>(core: &AsyncCx, name: &str, work: impl Future<Output = T>) -> Result<T, CmdError> {
    let activity = RunningActivity::begin(core, "archive", format!("Opening {name}"))?;
    match core.invocation() {
        Some(inv) => activity.wait(&inv, work).await,
        None => Ok(work.await),
    }
}

pub async fn visit(core: &AsyncCx, path: &Path, format: Format, how: Visit) -> Result<(), ReadError> {
    let read = visit_in(core, path, format, None);
    let (buf, created) = opening(core, &abbreviate(path), read).await??;
    core.update(|cx| {
        let view = list::target::show(cx, buf, how)?;
        if created {
            land_after_render(cx.editor(), buf, (view, None));
        }
        Ok::<_, CmdError>(())
    })??;
    Ok(())
}

fn create(
    cx: &mut Cx<'_>,
    path: PathBuf,
    format: Format,
    index: Arc<Index>,
    (listed, dirs): (Arc<Listed>, usize),
) -> Result<BufferId, CmdError> {
    let mode = ned_core::mode::named(cx.editor(), ARCHIVE_MODE)
        .ok_or_else(|| CmdError::user("Archives are not set up"))?;
    let name = format!("{}/", listing::shown(path.file_name().unwrap_or_default()));
    let ed = cx.editor();
    let buf = ed.create_buffer(
        BufferSpec::new(&name, BufferKind::Special)
            .tool(KIND)
            .in_dir(path.parent().map(Path::to_path_buf).unwrap_or_default())
            .with_flags(BufferFlags::READ_ONLY | BufferFlags::NO_LINE_NUMBERS),
    );
    if let Some(b) = ed.buffers.get_mut(buf) {
        b.provider = Some(Rc::new(ArchiveProvider));
        b.ext.insert(Listing {
            archive: path,
            format,
            index,
            dir: String::new(),
            sort: Sort::Name,
            marks: Arc::default(),
            listed,
            dirs,
            rendering: (false, false),
            spot: None,
        });
        b.ext.insert(KeepWindowStarts);
    }
    ned_core::mode::activate::set_major(cx, buf, mode).map_err(|e| CmdError::user(e.to_string()))?;
    let ed = cx.editor();
    look::refresh(ed, buf);
    let owner = match ed.ext.get::<Owner>() {
        Some(Owner(unit)) => *unit,
        None => {
            let unit = ed.units.open("archive listings");
            ed.ext.insert(Owner(unit));
            unit
        }
    };
    ed.subscribe(Subscription {
        id: SubId::default(),
        kind: EventKind::ViewVisibleRange,
        priority: 0,
        scope: Scope::Buffer(buf),
        once: false,
        is_async: false,
        callback: Callback::Rust(Rc::new(visible_range)),
        owner,
    });
    Ok(buf)
}

struct Owner(UnitId);

#[derive(Clone, Copy, Debug)]
pub(crate) struct Faces {
    header: FaceId,
    mark: FaceId,
    dimmed: FaceId,
    marked: FaceId,
    bar: FaceId,
    collapse: collapse::Faces,
}

impl Faces {
    pub(crate) fn of(ed: &Editor) -> Option<Faces> {
        let id = |name: &str| ed.reg.faces.id(name);
        Some(Faces {
            header: id("dir-header")?,
            mark: id("dir-mark")?,
            dimmed: id("dir-dimmed")?,
            marked: id("dir-marked-bar")?,
            bar: id("dir-header-line")?,
            collapse: collapse::Faces {
                dir: id(collapse::DIR_FACE)?,
                file: id(collapse::FILE_FACE)?,
                empty: id(collapse::EMPTY_FACE)?,
            },
        })
    }
}

struct Shown {
    header: String,
    listed: Arc<Listed>,
    marks: Arc<FxHashMap<Arc<str>, char>>,
    faces: Faces,
    names: crate::buffer::Faces,
}

pub(crate) fn ask_render(cx: &mut Cx<'_>, buf: BufferId, spot: Option<(ViewId, Option<Arc<str>>)>) {
    let Some(l) = state_mut(cx.editor(), buf) else {
        return;
    };
    if spot.is_some() {
        l.spot = spot;
    }
    if l.rendering.0 {
        l.rendering.1 = true;
        return;
    }
    l.rendering = (true, false);
    cx.spawn(TaskScope::Detached, "archive.render", move |core| {
        Box::pin(renders(core, buf))
    });
}

async fn renders(core: AsyncCx, buf: BufferId) {
    loop {
        let Ok(Some((shown, generation))) = core.read(|r| {
            let ed = r.editor();
            Some((shown(ed, buf)?, provider::current(ed, buf)))
        }) else {
            return;
        };
        let shown = Arc::new(shown);
        let _ = render_doc(&core, buf, generation, move |_| keyed_doc(&blocks(&shown))).await;
        let again = core.update(|cx| {
            let ed = cx.editor();
            settle(ed, buf);
            let l = state_mut(ed, buf)?;
            let again = std::mem::take(&mut l.rendering.1);
            l.rendering.0 = again;
            Some(again)
        });
        if again != Ok(Some(true)) {
            return;
        }
    }
}

fn shown(ed: &Editor, buf: BufferId) -> Option<Shown> {
    let l = state(ed, buf)?;
    let joined = l.archive.join(&l.dir);
    let place = if joined.is_absolute() {
        abbreviate_dir(&joined)
    } else {
        ned_platform::path::shown(&joined).into_owned()
    };
    Some(Shown {
        header: format!("  {}:", place.trim_end_matches('/')),
        listed: Arc::clone(&l.listed),
        marks: Arc::clone(&l.marks),
        faces: ed.ext.get::<Faces>().copied()?,
        names: ed.ext.get::<crate::buffer::Faces>().copied()?,
    })
}

fn blocks(shown: &Shown) -> Vec<KeyedBlock> {
    let mut out = Vec::with_capacity(shown.listed.entries.len() + 1);
    let mut header = KeyedBlock::new(HEADER_KEY, &shown.header);
    header
        .runs
        .push((2..shown.header.len() - 1, face(shown.faces.header)));
    header.item = Some(Item::new(ItemKind::Entry).with_flags(ItemFlags::SKIP));
    out.push(header);
    for (entry, line) in &shown.listed.entries {
        let mark = shown.marks.get(&entry.key).copied().unwrap_or(' ');
        let mut text = String::with_capacity(line.text.len() + 2);
        text.push(mark);
        text.push(' ');
        text.push_str(&line.text);
        let shift = |r: &std::ops::Range<usize>| r.start + 2..r.end + 2;
        let tag = Tag {
            entry: Arc::clone(entry),
            name: shift(&line.name),
            link: line.link.as_ref().map(shift),
            mode: Some(shift(&line.mode)),
            perms: line.perms.as_ref().map(shift),
            size: Some(shift(&line.size)),
            date: Some(shift(&line.date)),
            open: false,
        };
        let mut runs = Vec::new();
        if mark != ' ' {
            runs.push((0..mark.len_utf8(), face(shown.faces.mark)));
        }
        if let Some(f) = shown.names.name(entry, mark) {
            runs.push((tag.name.clone(), face(f)));
        }
        let mut h = FxHasher::default();
        (&entry.path, &text).hash(&mut h);
        out.push(KeyedBlock {
            key: Arc::clone(&entry.key),
            stamp: Some(h.finish()),
            item: Some(
                Item::new(ItemKind::Entry)
                    .with_mouse(tag.name.clone())
                    .with_payload(Arc::new(tag)),
            ),
            text,
            runs,
        });
    }
    out
}

fn settle(ed: &mut Editor, buf: BufferId) {
    if let Some(spot) = state_mut(ed, buf).and_then(|l| l.spot.take()) {
        place(ed, buf, spot);
    }
    let header = header_line(ed, buf);
    if let Some(b) = ed.buffers.get_mut(buf) {
        match header {
            Some(header) => b.ext.insert(header),
            None => b.ext.remove::<HeaderLine>(),
        };
    }
    decorate(ed, buf, None);
}

fn land_after_render(ed: &mut Editor, buf: BufferId, spot: (ViewId, Option<Arc<str>>)) {
    let Some(l) = state_mut(ed, buf) else {
        return;
    };
    if l.rendering.0 {
        l.spot = Some(spot);
    } else {
        place(ed, buf, spot);
    }
}

fn place(ed: &mut Editor, buf: BufferId, (view, key): (ViewId, Option<Arc<str>>)) {
    let Some(l) = state(ed, buf) else {
        return;
    };
    let index = match &key {
        None => (!l.listed.entries.is_empty()).then_some(0),
        Some(key) => l.listed.entries.iter().position(|(e, _)| e.key == *key),
    };
    // The header holds the first line, each entry one line after it.
    let at = index.and_then(|i| u32::try_from(i + 1).ok()).and_then(|line| {
        let start = ed.buffers.get(buf)?.text().line_range(line).start;
        name_start(ed, buf, entry_at(ed, buf, start)?.0)
    });
    if let Some(at) = at
        && let Some(v) = ed.views.get_mut(view).filter(|v| v.buffer == buf)
    {
        let primary = v.sels.primary_index();
        v.sels.set(primary, Selection::at(at));
    }
}

/// `view.visible_range` gives zero-based, inclusive bounds. A pending render decorates in `settle`.
fn visible_range(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if let (Some(Value::Handle(Handle::Buffer(buf))), Some(Value::Int(first)), Some(Value::Int(last))) =
        (args.first(), args.get(2), args.get(3))
    {
        let line = |n: &i64| u32::try_from(*n).unwrap_or(u32::MAX);
        let ed = cx.editor();
        if state(ed, *buf).is_some_and(|l| !l.rendering.0) {
            decorate(ed, *buf, Some((line(first), line(last))));
        }
    }
    Ok(Value::Nil)
}

fn shown_lines(ed: &Editor, buf: BufferId, also: Option<(u32, u32)>) -> Vec<(u32, u32)> {
    let mut lines: Vec<(u32, u32)> = ed
        .views
        .iter()
        .filter(|(_, v)| v.buffer == buf)
        .filter_map(|(_, v)| v.visible)
        .map(|r| (r.first_line, r.last_line))
        .chain(also)
        .map(|(first, last)| (first.saturating_sub(MARGIN), last.saturating_add(MARGIN)))
        .collect();
    lines.sort_unstable();
    let mut merged: Vec<(u32, u32)> = Vec::with_capacity(lines.len());
    for (first, last) in lines {
        match merged.last_mut() {
            Some((_, end)) if first <= end.saturating_add(1) => *end = (*end).max(last),
            _ => merged.push((first, last)),
        }
    }
    merged
}

pub(crate) fn redecorate_all(ed: &mut Editor) {
    let listings: Vec<BufferId> = ed
        .buffers
        .iter()
        .filter(|(_, b)| b.ext.get::<Listing>().is_some())
        .map(|(id, _)| id)
        .collect();
    for buf in listings {
        decorate(ed, buf, None);
    }
}

fn decorate(ed: &mut Editor, buf: BufferId, also: Option<(u32, u32)>) {
    let faces = ed.ext.get::<Faces>().copied();
    let chains = collapse::on(ed);
    let decorations = match (state(ed, buf), faces) {
        (Some(l), Some(faces)) => shown_lines(ed, buf, also)
            .into_iter()
            .flat_map(|(first, last)| collapsed(ed, buf, l, faces, chains, first..last.saturating_add(1)))
            .collect(),
        _ => Vec::new(),
    };
    let ns = ned_core::decor::namespace(ed, COLLAPSE);
    if let Some(b) = ed.buffers.get_mut(buf) {
        b.derived().decor.replace(ns, None, decorations);
    }
}

/// Single-child chain and whether it ends in a directory.
fn chain(index: &Index, dir: &str) -> (Vec<String>, bool) {
    let mut names = Vec::new();
    let mut at = dir.to_owned();
    while names.len() < MAX_CHAIN {
        let mut children = index.children(&at);
        let (Some(only), None) = (children.next(), children.next()) else {
            break;
        };
        names.push(only.name().to_owned());
        if !only.is_dir() {
            return (names, false);
        }
        at.clone_from(&only.path);
    }
    (names, true)
}

fn deepest(index: &Index, dir: &str) -> String {
    let (names, last_dir) = chain(index, dir);
    let through = if last_dir { names.len() } else { names.len() - 1 };
    names[..through]
        .iter()
        .fold(dir.to_owned(), |path, name| format!("{path}/{name}"))
}

fn collapsed(
    ed: &Editor,
    buf: BufferId,
    l: &Listing,
    faces: Faces,
    chains: bool,
    lines: std::ops::Range<u32>,
) -> Vec<Decoration> {
    let (Some(b), Some(by_name)) = (ed.buffers.get(buf), ed.ext.get::<crate::buffer::Faces>()) else {
        return Vec::new();
    };
    let text = b.text();
    let prefix = l.prefix();
    let mut out = Vec::new();
    for line in lines.start.max(1)..lines.end.min(text.line_count()) {
        let start = text.line_range(line).start;
        let Some((_, tag)) = entry_at(ed, buf, start).filter(|(_, tag)| tag.entry.is_dir) else {
            continue;
        };
        let mark = l.marks.get(&tag.entry.key).copied();
        let path = format!("{prefix}{}", tag.entry.key);
        let name = start + tag.name.start..start + tag.name.end;
        let (below, ends_in_dir) = if chains {
            chain(&l.index, &path)
        } else {
            (Vec::new(), true)
        };
        if below.is_empty() {
            if mark.is_none() && l.index.children(&path).next().is_none() {
                out.push(look::decoration(
                    name,
                    DecorKind::Highlight {
                        face: faces.collapse.empty,
                    },
                    0,
                ));
            }
            continue;
        }
        let drawn = match mark {
            Some(mark) => NameFaces {
                over: look::mark_tint(ed, mark)
                    .into_iter()
                    .chain(by_name.name(&tag.entry, mark))
                    .collect(),
                under: None,
            },
            None => NameFaces {
                over: smallvec::SmallVec::new(),
                under: by_name.name(&tag.entry, ' '),
            },
        };
        let text = chain_text(&below, ends_in_dir, faces.collapse, &drawn);
        out.push(look::decoration(
            name.end..name.end,
            DecorKind::Inline {
                text,
                side: Side::After,
                cursor: CursorRel::BeforeText,
            },
            0,
        ));
    }
    out
}

fn header_line(ed: &Editor, buf: BufferId) -> Option<HeaderLine> {
    let l = state(ed, buf)?;
    let faces = ed.ext.get::<Faces>().copied()?;
    let dirs = l.dirs;
    let files = l.listed.entries.len().saturating_sub(dirs);
    let mut pieces = vec![(look::counted(files, "file", "files"), faces.dimmed)];
    if dirs > 0 {
        pieces.push((look::counted(dirs, "directory", "directories"), faces.dimmed));
    }
    if !l.marks.is_empty() {
        pieces.push((format!("{} marked", l.marks.len()), faces.marked));
    }
    let mut place = format!(" {}", abbreviate_dir(&l.archive));
    if !l.dir.is_empty() {
        place.push_str(&l.dir);
        place.push('/');
    }
    Some(HeaderLine {
        left: StyledText {
            faces: Arc::from([(1..look::offset(place.len()), faces.header)]),
            text: Arc::from(place),
        },
        end: Some(look::header_end(pieces)),
        face: Some(faces.bar),
        ..HeaderLine::default()
    })
}

/// Keep point off the hidden header line.
pub(crate) struct LeaveHeader;

impl PostInvocationHook for LeaveHeader {
    fn after(&self, cx: &mut Cx<'_>, ended: &CommandEnd<'_>) {
        let inv = ended.inv;
        let ed = cx.editor();
        if state(ed, inv.buffer).is_none() {
            return;
        }
        let Some(b) = ed.buffers.get(inv.buffer) else {
            return;
        };
        let header = b.text().line_range(0).end;
        let first = b.items.first(|_, item| !item.flags.contains(ItemFlags::SKIP));
        let Some(to) = first.and_then(|item| name_start(ed, inv.buffer, item)) else {
            return;
        };
        if let Some(v) = ed.views.get_mut(inv.view).filter(|v| v.buffer == inv.buffer) {
            v.sels.update(|_, s| {
                if s.head <= header {
                    s.head = to;
                    s.goal = None;
                }
            });
        }
    }
}

fn name_start(ed: &Editor, buf: BufferId, item: ItemKey) -> Option<Pos> {
    let range = ed.buffers.get(buf)?.items.range(item)?;
    Some(range.start + tag_of(ed, buf, item)?.name.start)
}

fn at_point(ed: &Editor, inv: &Invocation) -> Option<(ItemKey, Arc<Tag>)> {
    let head = ed.views.get(inv.view)?.sels.primary().head;
    let text = ed.buffers.get(inv.buffer)?.text();
    entry_at(ed, inv.buffer, text.line_range(text.line_of(head)).start)
}

async fn navigate(
    core: &AsyncCx,
    buf: BufferId,
    view: ViewId,
    dir: String,
    spot: Option<Arc<str>>,
) -> CmdResult {
    let (archive, index, sort) = core
        .read(|r| state(r.editor(), buf).map(|l| (l.archive.clone(), Arc::clone(&l.index), l.sort)))?
        .ok_or_else(not_a_listing)?;
    let (listed, dirs) = list_dir(core, &archive, index, dir.clone(), sort).await?;
    core.update(|cx| {
        let l = state_mut(cx.editor(), buf).ok_or_else(not_a_listing)?;
        l.dir = dir;
        l.listed = listed;
        l.dirs = dirs;
        l.marks = Arc::default();
        ask_render(cx, buf, Some((view, spot)));
        Ok(())
    })?
}

async fn reread(core: &AsyncCx, buf: BufferId, cancel: &CancelToken) -> CmdResult {
    let (archive, format, mut dir, sort) = core
        .read(|r| state(r.editor(), buf).map(|l| (l.archive.clone(), l.format, l.dir.clone(), l.sort)))?
        .ok_or_else(not_a_listing)?;
    let format = super::format_for_visit(core, &archive).await.unwrap_or(format);
    let index = Arc::new(member::read_index(core, &archive, format, cancel).await?);
    while !index.has_dir(&dir) {
        dir = parent_of(&dir).to_owned();
    }
    let (listed, dirs) = list_dir(core, &archive, Arc::clone(&index), dir.clone(), sort).await?;
    cancel.check()?;
    core.update(|cx| {
        let ed = cx.editor();
        let spots: Vec<(ViewId, Option<Arc<str>>)> = ed
            .views
            .iter()
            .filter(|(_, v)| v.buffer == buf)
            .map(|(view, v)| {
                let at = entry_at(ed, buf, v.sels.primary().head);
                (view, at.map(|(_, t)| Arc::clone(&t.entry.key)))
            })
            .collect();
        let l = state_mut(ed, buf).ok_or_else(not_a_listing)?;
        let kept = listed.entries.iter().map(|(e, _)| &e.key);
        let marks = kept
            .filter(|_| l.dir == dir)
            .filter_map(|k| Some((Arc::clone(k), *l.marks.get(k)?)))
            .collect();
        l.marks = Arc::new(marks);
        l.index = index;
        l.format = format;
        l.dir = dir;
        l.listed = listed;
        l.dirs = dirs;
        let spot = spots.into_iter().next();
        ask_render(cx, buf, spot);
        Ok(())
    })?
}

struct ArchiveProvider;

impl BufferProvider for ArchiveProvider {
    fn refresh(
        &self,
        cx: AsyncCx,
        buf: BufferId,
        _why: Refresh,
    ) -> LocalBoxFuture<'static, Result<(), CmdError>> {
        Box::pin(async move {
            let cancel = cx
                .read(|r| {
                    let ed = r.editor();
                    provider::token(ed, buf, provider::current(ed, buf)?)
                })?
                .ok_or(CmdError::Cancelled)?;
            reread(&cx, buf, &cancel).await
        })
    }

    fn describe(&self) -> Cow<'static, str> {
        Cow::Borrowed("archive: the members of an archive")
    }
}

pub(crate) struct ArchiveBehavior;

impl ListBehavior for ArchiveBehavior {
    fn visit(
        &self,
        core: AsyncCx,
        buf: BufferId,
        item: ItemKey,
        how: Visit,
    ) -> LocalBoxFuture<'static, CmdResult> {
        Box::pin(async move {
            let (path, index, view) = core
                .read(|r| {
                    let ed = r.editor();
                    let tag = tag_of(ed, buf, item)?;
                    let l = state(ed, buf)?;
                    let view = list::target::selected_window(ed)?;
                    let path = format!("{}{}", l.prefix(), tag.entry.key);
                    Some((path, Arc::clone(&l.index), view))
                })?
                .ok_or_else(|| CmdError::user("No member on this line"))?;
            let member = followed(&index, &path).map_err(CmdError::user)?;
            if member.is_dir() {
                let to = if core.read(|r| collapse::on(r.editor()))? {
                    deepest(&index, &member.path)
                } else {
                    member.path.clone()
                };
                navigate(&core, buf, view, to, None).await
            } else {
                open_member(&core, buf, &member.path, how).await
            }
        })
    }

    fn up(&self, core: AsyncCx, buf: BufferId) -> LocalBoxFuture<'static, CmdResult> {
        Box::pin(async move { up(&core, buf).await })
    }

    fn landing(&self, ed: &Editor, buf: BufferId, item: ItemKey) -> Option<Pos> {
        name_start(ed, buf, item)
    }

    fn line_moves(&self) -> bool {
        true
    }

    fn click_follows_link(&self) -> bool {
        true
    }
}

fn followed<'a>(index: &'a Index, path: &str) -> Result<&'a Member, String> {
    let mut member = index.get(path).ok_or_else(|| format!("No member {path}"))?;
    for _ in 0..MAX_LINKS {
        let (FileType::Symlink, Some(target)) = (member.kind, &member.link) else {
            return Ok(member);
        };
        member = link_target(member.parent(), target)
            .and_then(|to| index.get(&to))
            .ok_or_else(|| {
                format!(
                    "{} is a link to {target}, which the archive does not hold",
                    member.path
                )
            })?;
    }
    Err(format!("{path} is a link in a loop"))
}

/// The path in the archive that a link in directory `dir` to `target` names: `None` when it leaves the
/// archive (absolute, or above its top).
fn link_target(dir: &str, target: &str) -> Option<String> {
    if target.starts_with('/') {
        return None;
    }
    let mut parts: Vec<&str> = dir.split('/').filter(|p| !p.is_empty()).collect();
    for part in target.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            name => parts.push(name),
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

async fn up(core: &AsyncCx, buf: BufferId) -> CmdResult {
    let (archive, dir, view) = core
        .read(|r| {
            let ed = r.editor();
            let l = state(ed, buf)?;
            Some((
                l.archive.clone(),
                l.dir.clone(),
                list::target::selected_window(ed)?,
            ))
        })?
        .ok_or_else(not_a_listing)?;
    if dir.is_empty() {
        let parent = archive.parent().map(Path::to_path_buf).unwrap_or_default();
        let key: Arc<str> = Arc::from(listing::key_of(archive.file_name().unwrap_or_default()));
        return core.update(|cx| crate::buffer::open(cx, parent, Visit::Here, Spot::Entry(key)).map(drop))?;
    }
    let (above, left) = dir.rsplit_once('/').unwrap_or(("", &dir));
    navigate(core, buf, view, above.to_owned(), Some(Arc::from(left))).await
}

#[derive(Clone, Debug)]
struct MemberOf {
    archive: PathBuf,
    path: String,
    // A successful refresh creates a new index even when the disk stamp is unchanged.
    index: std::sync::Weak<Index>,
    // Fingerprint the original bytes, since decoding can hide a BOM or escape invalid bytes.
    hash: u128,
    text_stamp: u64,
}

impl MemberOf {
    /// Save As turns the buffer into an independent file, even if its text is unchanged.
    fn of(buffer: &ned_core::Buffer) -> Option<&Self> {
        buffer.ext.get::<Self>().filter(|_| buffer.file.is_none())
    }
}

async fn open_member(core: &AsyncCx, buf: BufferId, path: &str, how: Visit) -> CmdResult {
    let (archive, format, index, member) = core
        .read(|r| {
            let l = state(r.editor(), buf)?;
            let member = l.index.get(path)?.clone();
            Some((l.archive.clone(), l.format, Arc::clone(&l.index), member))
        })?
        .ok_or_else(|| CmdError::user(format!("No member {path}")))?;
    let source = Arc::downgrade(&index);
    let opened = core.update(|cx| {
        let ed = cx.editor();
        let b = ed
            .buffers
            .iter()
            .find(|(_, b)| MemberOf::of(b).is_some_and(|old| old.index.ptr_eq(&source) && old.path == path))
            .map(|(id, _)| id)?;
        Some(list::target::show(cx, b, how).map(drop))
    })?;
    if let Some(shown) = opened {
        return shown;
    }
    let read = async {
        let cancel = core.work_cancel().unwrap_or_else(CancelToken::detached);
        let bytes = member::read_member(core, (&archive, format), &index, &member, &cancel).await?;
        let result = core
            .services()
            .cpu
            .run(Prio::Interactive, cancel.clone(), move |tok| {
                decode_member(&bytes, tok)
            })
            .await??;
        cancel.check()?;
        Ok::<_, CmdError>(result)
    };
    let (hash, text, meta) = opening(core, path, read).await??;
    core.update(|cx| {
        let of = MemberOf {
            archive,
            path: member.path.clone(),
            index: source,
            hash,
            text_stamp: text.stamp(),
        };
        let b = member_buffer(cx, of, &member, (text, meta))?;
        list::target::show(cx, b, how).map(drop)
    })?
}

fn decode_member(bytes: &[u8], cancel: &CancelToken) -> Result<(u128, Text, Option<TextMeta>), Cancelled> {
    let mut hash = xxhash_rust::xxh3::Xxh3Default::new();
    for chunk in bytes.chunks(1 << 20) {
        cancel.check()?;
        hash.update(chunk);
    }
    let hash = hash.digest128();
    cancel.check()?;
    let decoded = decode(bytes);
    cancel.check()?;
    match decoded {
        Ok((text, meta)) => {
            // read_as takes only metadata, so keep mixed line breaks verbatim.
            let meta = FileForm::read(&text, meta).written_meta();
            Ok((hash, text, Some(meta)))
        }
        Err(_) => Ok((hash, raw_member(bytes, || cancel.check())?, None)),
    }
}

/// A raw view can expand fourfold. Build the rope in parts so a quit can stop the expansion.
fn raw_member(mut bytes: &[u8], mut check: impl FnMut() -> Result<(), Cancelled>) -> Result<Text, Cancelled> {
    let mut text = Text::new();
    while !bytes.is_empty() {
        check()?;
        let mut end = bytes.len().min(RAW_PART);
        // Include a split character's continuation bytes. A malformed run may be arbitrarily long.
        while end < RAW_PART + 3 && bytes.get(end).is_some_and(|b| b & 0xc0 == 0x80) {
            end += 1;
        }
        text = text.appended(&raw_view(&bytes[..end]));
        bytes = &bytes[end..];
    }
    Ok(text)
}

fn member_buffer(
    cx: &mut Cx<'_>,
    of: MemberOf,
    member: &Member,
    (text, meta): (Text, Option<TextMeta>),
) -> Result<BufferId, CmdError> {
    let ed = cx.editor();
    let matches: Vec<_> = ed
        .buffers
        .iter()
        .filter_map(|(id, b)| {
            let old = MemberOf::of(b)?;
            (old.hash == of.hash && old.path == of.path && old.archive == of.archive)
                .then_some((id, old.text_stamp))
        })
        .collect();
    for (id, stamp) in matches {
        ed.flush(id);
        if let Some(b) = ed.buffers.get_mut(id)
            && !b.modified()
            && b.text().stamp() == stamp
            && let Some(old) = b.ext.get_mut::<MemberOf>()
        {
            old.index = of.index;
            if let Some(source) = b.ext.get_mut::<OwnText>() {
                source.mode = member.mode;
            }
            ned_base::defer_drop(text);
            return Ok(id);
        }
    }
    let archive_name = listing::shown(of.archive.file_name().unwrap_or_default());
    let props = BufferProps {
        visibility: Some(Visibility::Listed),
        ..BufferProps::new(Role::Tool, KIND)
    };
    let spec = BufferSpec::new(
        &format!("{} ({archive_name})", member.name()),
        BufferKind::Special,
    )
    .with_props(props)
    .in_dir(of.archive.parent().map(Path::to_path_buf).unwrap_or_default())
    .with_text(text.clone())
    .with_flags(BufferFlags::READ_ONLY);
    let b = ed.create_buffer(spec);
    let mode = if meta.is_some() {
        detect(ed, Some(Path::new(&member.path)), &text)
    } else {
        None
    };
    if let Some(buffer) = ed.buffers.get_mut(b) {
        if meta.is_some() {
            buffer.ext.insert(OwnText { mode: member.mode });
        }
        ned_core::compare::base::read_as(buffer, meta);
        buffer.ext.insert(of);
    }
    set_major_for_display(cx, b, mode.unwrap_or(PLAIN)).map_err(|err| CmdError::user(err.to_string()))?;
    Ok(b)
}

fn chosen(ed: &Editor, inv: &Invocation) -> Result<Vec<Arc<str>>, CmdError> {
    let l = state(ed, inv.buffer).ok_or_else(not_a_listing)?;
    if !l.marks.is_empty() {
        let names: Vec<Arc<str>> = l
            .listed
            .entries
            .iter()
            .filter(|(e, _)| l.marks.contains_key(&e.key))
            .map(|(e, _)| Arc::clone(&e.key))
            .collect();
        return Ok(names);
    }
    let (_, tag) = at_point(ed, inv).ok_or_else(|| CmdError::user("No member on this line"))?;
    Ok(vec![Arc::clone(&tag.entry.key)])
}

fn mark_at_point(cx: &mut Cx<'_>, inv: &Invocation, mark: char) -> CmdResult {
    let ed = cx.editor();
    ed.flush(inv.buffer);
    let (item, tag) = at_point(ed, inv).ok_or_else(|| CmdError::user("No member on this line"))?;
    let next = ed
        .buffers
        .get(inv.buffer)
        .and_then(|b| b.items.following(item, |_, i| !i.flags.contains(ItemFlags::SKIP)));
    let next = next.and_then(|n| name_start(ed, inv.buffer, n));
    let l = state_mut(ed, inv.buffer).ok_or_else(not_a_listing)?;
    let marks = Arc::make_mut(&mut l.marks);
    if mark == ' ' {
        marks.remove(&tag.entry.key);
    } else {
        marks.insert(Arc::clone(&tag.entry.key), mark);
    }
    if let (Some(at), Some(v)) = (next, ed.views.get_mut(inv.view)) {
        let primary = v.sels.primary_index();
        v.sels.set(primary, Selection::at(at));
    }
    ask_render(cx, inv.buffer, None);
    Ok(())
}

pub(crate) fn mark(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    mark_at_point(cx, inv, '*')
}

pub(crate) fn unmark(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    mark_at_point(cx, inv, ' ')
}

pub(crate) fn unmark_all(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let l = state_mut(cx.editor(), inv.buffer).ok_or_else(not_a_listing)?;
    l.marks = Arc::default();
    ask_render(cx, inv.buffer, None);
    Ok(())
}

/// A later sort or directory change takes precedence while the CPU pool sorts.
pub(crate) fn sort(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let (listed, sort, key) = core.update(|cx| {
            let ed = cx.editor();
            let key = at_point(ed, &inv).map(|(_, tag)| Arc::clone(&tag.entry.key));
            let l = state_mut(ed, inv.buffer).ok_or_else(not_a_listing)?;
            l.sort = match l.sort {
                Sort::Name => Sort::Date,
                Sort::Date => Sort::Name,
            };
            Ok::<_, CmdError>((Arc::clone(&l.listed), l.sort, key))
        })??;
        let from = Arc::clone(&listed);
        let sorted = core
            .services()
            .cpu
            .run(Prio::Interactive, CancelToken::detached(), move |_| {
                Arc::new(from.resorted(sort))
            })
            .await?;
        core.update(|cx| {
            let l = state_mut(cx.editor(), inv.buffer).ok_or_else(not_a_listing)?;
            if l.sort == sort && Arc::ptr_eq(&l.listed, &listed) {
                l.listed = sorted;
                ask_render(cx, inv.buffer, Some((inv.view, key)));
            }
            Ok(())
        })?
    })
}

pub(crate) fn extract(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let (names, archive, format, index, prefix) = core.update(|cx| {
            let ed = cx.editor();
            ed.flush(inv.buffer);
            let names = chosen(ed, &inv)?;
            let l = state(ed, inv.buffer).ok_or_else(not_a_listing)?;
            Ok::<_, CmdError>((
                names,
                l.archive.clone(),
                l.format,
                Arc::clone(&l.index),
                l.prefix(),
            ))
        })??;
        let what = match names.as_slice() {
            [one] => one.to_string(),
            many => format!("{} members", many.len()),
        };
        let start = ned_platform::fs::ssh::parent(&archive).unwrap_or_default();
        let spec = ArgSpec::File {
            prompt: Arc::from(format!("Extract {what} to: ")),
            must_exist: false,
            dir_only: true,
        };
        let into = match ask_file_in(&core, Asker::of(&inv), &spec, &start, TARGET_HISTORY).await? {
            ArgValue::Path(p) if !p.as_os_str().is_empty() => p,
            ArgValue::Text(t) if !t.is_empty() => crate::buffer::expand(&start, &t),
            _ => return Err(CmdError::user("No directory given")),
        };
        let mut items = targets(&index, &prefix, &names, &into)?;
        let root = Directory::Chosen(&into);
        let job = std::rc::Rc::new(inv.cancel.clone());
        core.update(|cx| crate::jobs::stop_on_quit(cx.editor(), inv.buffer, &job))?;
        let mut approved = {
            let activity = RunningActivity::begin(
                &core,
                "archive",
                format!("Extracting {what} to {}", abbreviate_dir(&into)),
            )?;
            activity
                .wait(
                    &inv,
                    member::existing(&*core.services().vfs, &archive, root, &items, None, &job),
                )
                .await??
        };
        let kept = confirm_extraction(&core, &job, &into, &mut items, &mut approved).await?;
        let cancel = job.child();
        let label = format!("Extract {what} to {}", abbreviate_dir(&into));
        let _writing = core.update(|cx| crate::ops::track(cx.editor(), label, &cancel))?;
        let written = member::extract(
            &core,
            (&archive, format),
            (root, &index),
            items,
            &approved,
            &cancel,
        )
        .await?;
        job.check()?;
        report_extraction(&core, &what, &into, written, kept)
    })
}

fn report_extraction(core: &AsyncCx, what: &str, into: &Path, written: usize, kept: usize) -> CmdResult {
    let files = if kept == 1 { "file" } else { "files" };
    let said = if written == 0 {
        format!("Kept {kept} {files} in {}", abbreviate_dir(into))
    } else {
        let mut said = format!("Extracted {what} to {}", abbreviate_dir(into));
        if kept > 0 {
            said.push_str(&format!(", keeping {kept} {files} there"));
        }
        said
    };
    core.update(|cx| cx.editor().message_literal(said))?;
    Ok(())
}

/// Reject paths through archive symlinks that could redirect writes outside `into`.
fn targets(index: &Index, prefix: &str, names: &[Arc<str>], into: &Path) -> Result<Vec<Extract>, CmdError> {
    let mut seen = FxHashSet::default();
    let mut out = Vec::new();
    for name in names {
        let path = format!("{prefix}{name}");
        for m in index.subtree(&path) {
            if let Some(link) = index.link_above(&m.path) {
                return Err(CmdError::user(format!(
                    "{} lies through the link {link}: extract it with bsdtar",
                    m.path
                )));
            }
            if seen.insert(m.path.as_str()) {
                let rel = m.path.strip_prefix(prefix).unwrap_or(&m.path);
                out.push(Extract {
                    member: m.clone(),
                    to: into.join(index.relative_path(rel)),
                });
            }
        }
    }
    Ok(out)
}

/// Act extracts beside the archive, including formats that the listing puts in a subdirectory.
pub(super) fn extract_here(
    core: AsyncCx,
    inv: Invocation,
    archive: PathBuf,
) -> Option<LocalBoxFuture<'static, CmdResult>> {
    let format = Format::of(&archive)?;
    let into = ned_platform::fs::ssh::parent(&archive)?;
    Some(Box::pin(async move {
        let what = abbreviate(&archive);
        let _activity = RunningActivity::begin(&core, "act", format!("Extracting {what}"))?;
        let cancel = inv.cancel.child();
        let format = super::format_for_visit(&core, &archive).await.unwrap_or(format);
        let _writing =
            core.update(|cx| crate::ops::track(cx.editor(), format!("Extract {what}"), &cancel))?;
        let (written, kept) =
            unpack(&core, &archive, format, Directory::Chosen(&into), None, &cancel).await?;
        if written > 0 || kept > 0 {
            report_extraction(&core, &what, &into, written, kept)?;
        }
        Ok(())
    }))
}

/// Unpack one archive with the same per-path consent as a listing extraction.
pub(crate) async fn unpack(
    core: &AsyncCx,
    archive: &Path,
    format: Format,
    root: Directory<'_>,
    reserved: Option<&Reserved>,
    cancel: &CancelToken,
) -> Result<(usize, usize), CmdError> {
    if crate::jobs::same_host(archive, root.path())
        && let Some(result) = unpack_on_host(core, archive, format, root, reserved, cancel).await?
    {
        return Ok(result);
    }
    unpack_members(core, archive, format, root, reserved, cancel).await
}

async fn unpack_members(
    core: &AsyncCx,
    archive: &Path,
    format: Format,
    root: Directory<'_>,
    reserved: Option<&Reserved>,
    cancel: &CancelToken,
) -> Result<(usize, usize), CmdError> {
    let into = root.path();
    let index =
        ned_core::command::cancellable(cancel, member::read_index(core, archive, format, cancel)).await??;
    let names: Vec<Arc<str>> = index.children("").map(|m| Arc::from(m.name())).collect();
    let mut items = targets(&index, "", &names, into)?;
    let mut approved =
        member::existing(&*core.services().vfs, archive, root, &items, reserved, cancel).await?;
    let kept = confirm_extraction(core, cancel, into, &mut items, &mut approved).await?;
    let written = member::extract(core, (archive, format), (root, &index), items, &approved, cancel).await?;
    Ok((written, kept))
}

/// ZIP names that normalize to the same path must use the browser's last
/// ordinal. Write into an empty tree so other file system aliases also
/// fail before any of the user's files are changed.
async fn stage_zip(
    core: &AsyncCx,
    tools: &crate::attrs::Tools,
    archive: &Path,
    stage: &Path,
) -> Result<PathBuf, CmdError> {
    let index = member::read_index(core, archive, Format::Zip, &tools.cancel).await?;
    if index.repeated_paths.is_empty()
        && let Some(out) = member::stage_archive(core, tools, archive, Format::Zip, stage).await?
        && member::matches_zip(tools, &out, &index).await?
    {
        return Ok(out);
    }
    let out = stage.join("zip");
    let names: Vec<Arc<str>> = index.children("").map(|m| Arc::from(m.name())).collect();
    let items = targets(&index, "", &names, &out)?;
    tools
        .vfs
        .create_dir_all(&out)
        .await
        .map_err(|err| CmdError::user(err.to_string()))?;
    member::extract(
        core,
        (archive, Format::Zip),
        (Directory::Derived(&out), &index),
        items,
        &member::Approved::default(),
        &tools.cancel,
    )
    .await?;
    if !member::matches_zip(tools, &out, &index).await? {
        return Err(CmdError::user("The extracted names do not match the ZIP archive"));
    }
    Ok(out)
}

/// The archiver never sees the user's files, even if a name appears between
/// checking for conflicts and publishing.
async fn unpack_on_host(
    core: &AsyncCx,
    archive: &Path,
    format: Format,
    root: Directory<'_>,
    reserved: Option<&Reserved>,
    cancel: &CancelToken,
) -> Result<Option<(usize, usize)>, CmdError> {
    let tools = crate::attrs::Tools::of(core, cancel);
    let vfs = &*tools.vfs;
    let into = root.path();
    let Some(parent) = ned_platform::fs::ssh::parent(archive) else {
        return Ok(None);
    };
    cancel.check()?;
    // ZIP and 7z derive a folder from the archive name. It may be on a
    // different volume, but a link cannot choose where we stage or publish.
    let inside = matches!(root, Directory::Derived(_)) && root.exists(vfs, cancel).await?;
    let base = if inside { into } else { &parent };
    let Ok(stage) = crate::compress::create_stage(&tools, base).await else {
        cancel.check()?;
        return Ok(None);
    };
    let result = async {
        cancel.check()?;
        let contents = if format == Format::Zip {
            stage_zip(core, &tools, archive, &stage).await?
        } else if let Some(out) = member::stage_archive(core, &tools, archive, format, &stage).await? {
            member::filter_stage(&tools, &out).await?;
            out
        } else {
            return Ok(None);
        };
        let mut items = member::staged_targets(vfs, &contents, into, cancel).await?;
        let mut approved = member::existing(vfs, archive, root, &items, reserved, cancel).await?;
        let kept = confirm_extraction(core, cancel, into, &mut items, &mut approved).await?;
        let written = member::publish_staged(vfs, &contents, root, &items, &approved, cancel).await?;
        Ok(Some((written, kept)))
    }
    .await;
    if inside {
        // A substituted folder could redirect removal of the private tree too.
        root.exists(vfs, &CancelToken::never()).await?;
    }
    member::clean_stage(vfs, &stage, result).await
}

/// Consent covers only the paths found before the prompt. A new file must be left alone.
async fn confirm_extraction(
    core: &AsyncCx,
    cancel: &CancelToken,
    into: &Path,
    items: &mut Vec<Extract>,
    approved: &mut member::Approved,
) -> Result<usize, CmdError> {
    let count = approved.len();
    if count == 0 {
        return Ok(0);
    }
    let asker = Asker::for_task(core, cancel.clone())?.ok_or(CmdError::Cancelled)?;
    let files = if count == 1 { "file exists" } else { "files exist" };
    let prompt = format!("{} {files} in {}: overwrite? ", count, abbreviate_dir(into));
    let spec = ArgSpec::YesNo {
        prompt: Arc::from(prompt),
    };
    if matches!(ask(core, asker, &spec, None).await?, ArgValue::Bool(true)) {
        return Ok(0);
    }
    items.retain(|item| !approved.contains_key(&item.to));
    approved.clear();
    Ok(count)
}

pub(crate) fn install_faces(ed: &mut Editor) -> bool {
    match Faces::of(ed) {
        Some(faces) => {
            ed.ext.insert(faces);
            true
        }
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn member(path: &str, kind: FileType) -> Member {
        Member {
            path: path.to_owned(),
            kind,
            ordinal: Some(0),
            ..Member::default()
        }
    }

    #[test]
    fn raw_member_conversion_stops_between_parts_and_retries_without_splitting_utf8() {
        let mut bytes = vec![0xff; RAW_PART - 1];
        bytes.extend_from_slice("🌍".as_bytes());
        bytes.extend_from_slice(&[0x80; 8]);
        let cancel = CancelToken::detached();
        let mut checks = 0;
        let stopped = raw_member(&bytes, || {
            checks += 1;
            if checks == 2 {
                cancel.cancel();
            }
            cancel.check()
        });
        assert_eq!(stopped, Err(Cancelled));
        let (hash, text, meta) = decode_member(&bytes, &CancelToken::never()).unwrap();
        assert_eq!(hash, xxhash_rust::xxh3::xxh3_128(&bytes));
        assert_eq!(text, raw_view(&bytes));
        assert!(meta.is_none());
    }

    #[test]
    fn nothing_is_extracted_through_a_link_of_the_archive() {
        let index = Index::new(vec![
            member("out", FileType::Symlink),
            member("out/x", FileType::Regular),
        ]);
        let err = targets(&index, "", &[Arc::from("out")], Path::new("/t")).err();
        assert!(err.is_some_and(|e| e.to_string().contains("lies through the link out")));
    }

    #[test]
    fn fallback_unpack_respects_another_batch_output_through_a_directory_alias() {
        let mut h = ned_app::headless::Harness::new(Default::default()).unwrap();
        let archive = h.path("pack.zip");
        let files = crate::archive::index::tests::zip_of(&[("old", b"replace"), ("new", b"new")]);
        h.fixture().write("pack/old", "keep").unwrap();
        let into = h.path("pack");
        let alias = h.path("alias");
        let result = h.run("unpack members", move |core| async move {
            let vfs = &*core.services().vfs;
            vfs.write_new(&archive, files.into(), 0o600).await.unwrap();
            if ned_platform::RUNNING_ON_WINDOWS {
                vfs.junction(&into, &alias, false).await.unwrap();
            } else {
                vfs.symlink(&into, &alias).await.unwrap();
            }
            let mut reserved = Reserved::default();
            reserved.reserve(&vfs.canonicalize(&into).await.unwrap(), &into.join("old"));
            unpack_members(
                &core,
                &archive,
                Format::Zip,
                Directory::Chosen(&alias),
                Some(&reserved),
                &CancelToken::detached(),
            )
            .await
        });
        let err = result.unwrap().unwrap_err();
        assert!(err.to_string().contains("another input or output"), "{err}");
        assert_eq!(h.fixture().read("pack/old").as_deref(), Some("keep"));
        assert!(h.fixture().read("pack/new").is_none());
    }

    #[test]
    fn fallback_unpack_rechecks_the_output_folder_after_consent() {
        use std::cell::RefCell;
        use std::time::Duration;

        let mut h = ned_app::headless::Harness::new(Default::default()).unwrap();
        let archive = h.path("pack.zip");
        let files = crate::archive::index::tests::zip_of(&[("old", b"replace"), ("new", b"new")]);
        h.fixture().write("pack/old", "keep").unwrap();
        let into = h.path("pack");
        let result = Rc::new(RefCell::new(None));
        let done = Rc::clone(&result);
        h.run("unpack members", move |core| async move {
            let vfs = &*core.services().vfs;
            vfs.write_new(&archive, files.into(), 0o600).await.unwrap();
            let written = unpack_members(
                &core,
                &archive,
                Format::Zip,
                Directory::Derived(&into),
                None,
                &CancelToken::detached(),
            )
            .await;
            *done.borrow_mut() = Some(written);
        });
        let limit = Duration::from_secs(10);
        h.wait_for(|h| h.screen().replace('\n', "").contains("overwrite?"), limit)
            .unwrap();
        let outside = h.path("outside");
        let link = h.path("pack");
        h.run("substitute directory", move |core| async move {
            let vfs = &*core.services().vfs;
            vfs.rename(&link, &outside).await?;
            if ned_platform::RUNNING_ON_WINDOWS {
                vfs.junction(&outside, &link, false).await
            } else {
                vfs.symlink(&outside, &link).await
            }
        })
        .unwrap()
        .unwrap();
        h.keys("n");
        h.wait_for(|_| result.borrow().is_some(), limit).unwrap();
        let err = result.take().unwrap().unwrap_err();
        assert!(err.to_string().contains("Cannot write"), "{err}");
        assert_eq!(h.fixture().read("outside/old").as_deref(), Some("keep"));
        let new = h.path("outside/new");
        let stat = h.run("check extraction", move |core| async move {
            core.services().vfs.lstat(&new).await
        });
        assert!(ned_platform::fs::if_present(stat.unwrap()).unwrap().is_none());
    }
}
