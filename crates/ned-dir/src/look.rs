// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Listing decorations leave the mark column and other text intact for editing and copying.
//! Tree rows follow the proportions of Zed's project panel.

use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use ned_base::{BufferId, FaceId, Pos, SubId, ViewId};
use ned_core::command::dispatch::{CommandEnd, PostInvocationHook};
use ned_core::decor::icon::{FILE, Icon, IconShape, extension, file_icon};
use ned_core::decor::lines::{self, LineLook, LineLookSlot, LineSight};
use ned_core::event::bus::{Scope, Subscription};
use ned_core::event::kinds::EventKind;
use ned_core::face::{FaceSpec, VARIABLE_PITCH_FACE, ensure_face, palette_face};
use ned_core::files::visit::abbreviate_dir;
use ned_core::files::{SizeFlavor, human_readable};
use ned_core::option::opt;
use ned_core::redisplay::HeaderLine;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::value::{Callback, Handle, Value};
use ned_core::view::side::SideFamily;
use ned_core::{CmdError, Cx, Editor};
use ned_platform::fs::FileType;
use ned_text::{
    CursorRel, DecorKind, DecorScope, Decoration, FoldPlaceholder, FringeBitmap, FringeItem, FringeSide,
    Gravity, Reveal, Side, StyledText, Text, VcsKind,
};

use crate::buffer::{self, DIR_MODE, SUBTREE_PREFIX, Tag};
use crate::listing::Entry;

ned_core::declare_options! {
    /// Whether listings tint the line of a window's point a faint yellow (`dir-hl-line`,
    /// `dir-hl-line-inactive` in other windows), under a mark's tint; off, only the cursor shows it.
    pub LINE_HIGHLIGHT: bool = "dir.line_highlight", default false, scopes GLOBAL, flags PERSIST,
        example true;
}

pub const SIDE_NAME_FACE: &str = "dir-side-name";

const FOLDER: Icon = Icon::new("folder", "\u{f07b}", "/");
const FOLDER_GIT: Icon = Icon::new("folder-git", "\u{e5fb}", "/");
const FOLDER_LINK: Icon = Icon::new("folder-symlink", "\u{f482}", "@");
const FILE_LINK: Icon = Icon::new("file-symlink", "\u{f481}", "@");
const EXECUTABLE: Icon = Icon::new("executable", "\u{f013}", "*");

pub fn icon(entry: &Entry) -> Icon {
    let name = entry.ls.name.rsplit('/').next().unwrap_or_default();
    if entry.is_link() {
        return if entry.is_dir { FOLDER_LINK } else { FILE_LINK };
    }
    if entry.is_dir {
        return if name == ".git" { FOLDER_GIT } else { FOLDER };
    }
    file_icon(name).unwrap_or(
        if entry.ls.kind == FileType::Regular && entry.ls.mode & 0o111 != 0 {
            EXECUTABLE
        } else {
            FILE
        },
    )
}

const OTHER_MARKS: usize = 3;

#[derive(Clone, Copy, Debug)]
struct Faces {
    icon: FaceId,
    dimmed: FaceId,
    muted: FaceId,
    header_line: FaceId,
    header: FaceId,
    /// The tint of a line and its fringe bar by mark kind: `*`, `D`, then the others.
    marks: [(FaceId, FaceId); 2 + OTHER_MARKS],
    /// Current line in selected and unselected windows.
    current: (FaceId, FaceId),
    tree_name: FaceId,
    side: Option<ned_core::view::side::style::Faces>,
}

impl Faces {
    fn mark(&self, mark: char) -> (FaceId, FaceId) {
        match mark {
            '*' => self.marks[0],
            'D' => self.marks[1],
            other => self.marks[2 + other as usize % OTHER_MARKS],
        }
    }
}

/// The window header replaces the directory line only once an entry follows it.
fn folds_header(text: &Text) -> bool {
    text.line_count() > 1 && !text.line_range(1).is_empty()
}

#[derive(Debug)]
struct ListingLook {
    faces: Faces,
    tree: bool,
    /// Cache options on the core thread for drawing on other threads.
    line_highlight: AtomicBool,
    prose: AtomicBool,
    /// Bump when an option changes so cached line decorations are rebuilt.
    epoch: AtomicU64,
}

const ARROW: &str = " -> ";

/// Keep tints below other highlights.
const TINT_PRIORITY: i32 = -20;

pub(crate) fn decoration(range: Range<Pos>, kind: DecorKind, priority: i32) -> Decoration {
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

fn tint(line: &Range<Pos>, face: FaceId, priority: i32, f: &mut dyn FnMut(Decoration)) {
    f(decoration(line.clone(), DecorKind::LineBand { face }, priority));
    f(decoration(line.clone(), DecorKind::Highlight { face }, priority));
}

impl LineLook for ListingLook {
    fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::Relaxed)
    }

    fn line(&self, sight: &LineSight<'_>, line: u32, f: &mut dyn FnMut(Decoration)) {
        let text = sight.text;
        let range = text.line_range(line);
        if line == 0 {
            if folds_header(text) {
                f(decoration(
                    range.start..range.end + 1,
                    DecorKind::Fold {
                        placeholder: FoldPlaceholder::None,
                        reveal: Reveal::Never,
                    },
                    0,
                ));
            }
            return;
        }
        // Draw the mark last so its band wins over the current line.
        if let Some((current, selected)) = sight.current
            && current == line
        {
            if self.tree {
                if let Some(side) = &self.faces.side {
                    ned_core::view::side::style::current_row(side, sight, line, f);
                }
            } else if self.line_highlight.load(Ordering::Relaxed) {
                let (on, off) = self.faces.current;
                tint(&range, if selected { on } else { off }, TINT_PRIORITY - 1, f);
            }
        }
        if let Some((tag, s)) = sight
            .items
            .starting_at(range.start)
            .and_then(|(item, payload)| Some((payload.downcast_ref::<Tag>()?, item.start)))
        {
            let shown = text.slice(range.clone()).to_cow();
            self.entry(&shown, s, tag, &range, f);
        }
    }
}

impl ListingLook {
    fn entry(&self, shown: &str, s: Pos, tag: &Tag, range: &Range<Pos>, f: &mut dyn FnMut(Decoration)) {
        let faces = &self.faces;
        let side = faces.side.filter(|_| self.tree);
        let at = |r: Range<usize>| s + r.start..s + r.end;
        // A name edit may have shortened the line since the tag was made.
        let dim = |r: Range<usize>, face: FaceId, f: &mut dyn FnMut(Decoration)| {
            let r = r.start..r.end.min(shown.len());
            if !r.is_empty() {
                f(decoration(at(r), DecorKind::Highlight { face }, 0));
            }
        };
        let Some(mark) = shown.chars().next() else {
            return;
        };
        // The icon first: it needs only the name's start, which a name edit leaves in place.
        if tag.name.start <= shown.len() {
            let inline = match side {
                Some(side) => tree_lead(&side, &tag.entry, tag.open),
                None => {
                    let glyph = icon(&tag.entry).glyph;
                    StyledText {
                        text: Arc::from(format!("{glyph} ")),
                        faces: Arc::from([(0..offset(glyph.len()), faces.icon)]),
                    }
                }
            };
            f(decoration(
                at(tag.name.start..tag.name.start),
                DecorKind::Inline {
                    text: inline,
                    side: Side::Before,
                    cursor: CursorRel::AfterText,
                },
                0,
            ));
        }
        let column = mark.len_utf8() + 1;
        let depth = usize::from(tag.entry.depth);
        let (hidden, padding) = match side {
            Some(side) => (
                column + depth * SUBTREE_PREFIX.len(),
                ned_core::view::side::style::tree_indent(&side, depth),
            ),
            None => (column, StyledText::plain(" ", None)),
        };
        f(decoration(
            at(0..hidden.min(shown.len())),
            DecorKind::Conceal {
                replacement: Some(padding),
            },
            0,
        ));
        if mark != ' ' {
            let (line, bar) = faces.mark(mark);
            tint(range, line, TINT_PRIORITY, f);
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
        let prefix = column + depth * SUBTREE_PREFIX.len();
        dim(column..prefix, faces.dimmed, f);
        if let (Some(mode), Some(size), Some(date)) = (&tag.mode, &tag.size, &tag.date) {
            dim(mode.start..size.start, faces.dimmed, f);
            dim(size.clone(), faces.muted, f);
            dim(size.end..date.start, faces.dimmed, f);
            dim(date.clone(), faces.muted, f);
        }
        let name = tag.name.start..tag.name.end.min(shown.len());
        let Some(listed) = shown.get(name.clone()) else {
            return;
        };
        let base = listed.rfind('/').map_or(0, |slash| slash + 1);
        dim(name.start..name.start + base, faces.dimmed, f);
        if mark == ' '
            && !tag.entry.is_dir
            && let Some(dot) = extension(&listed[base..])
        {
            dim(name.start + base + dot..name.end, faces.muted, f);
        }
        // Editing the name can move the arrow away from the stored offset.
        if let Some(link) = &tag.link
            && let Some(arrow) = link.start.checked_sub(ARROW.len())
            && shown.get(arrow..link.start) == Some(ARROW)
        {
            dim(arrow..link.start, faces.dimmed, f);
        }
        if let Some(side) = side {
            f(decoration(
                at(name.clone()),
                DecorKind::Highlight { face: side.name },
                -1,
            ));
            if self.prose.load(Ordering::Relaxed) {
                f(ned_core::view::side::prose(
                    at(name.start..shown.len()),
                    faces.tree_name,
                ));
            }
        }
    }
}

fn tree_lead(side: &ned_core::view::side::style::Faces, entry: &Entry, open: bool) -> StyledText {
    let (chevron, shape) = match (entry.is_dir, open) {
        (true, true) => (Some(IconShape::ChevronDown), IconShape::FolderOpen),
        (true, false) => (Some(IconShape::ChevronRight), IconShape::Folder),
        (false, _) => (None, IconShape::File),
    };
    let lead = chevron.map_or(" ", |c| c.frames()[0]);
    let icon = ned_core::view::side::style::icon_text(shape.frames()[0]);
    let span = offset(lead.len())..offset(lead.len() + icon.len());
    let mut faces = Vec::with_capacity(2);
    if let Some(chevron) = chevron {
        faces.push((0..offset(lead.len()), side.shape(chevron)));
    }
    faces.push((span, side.shape(shape)));
    StyledText {
        text: Arc::from(format!("{lead}{icon} ")),
        faces: Arc::from(faces),
    }
}

#[derive(Clone, Debug)]
struct Shared(Arc<ListingLook>);

#[derive(Clone, Debug)]
struct TreeShared(Arc<ListingLook>);

pub(crate) fn refresh(ed: &mut Editor, buf: BufferId) {
    let tree = buffer::state(ed, buf).is_some_and(|d| d.side);
    if tree {
        side_font(ed, buf);
    }
    let Some(look) = (if tree { tree_look(ed) } else { shown(ed) }).map(Arc::clone) else {
        if let Some(b) = ed.buffers.get_mut(buf) {
            b.ext.remove::<LineLookSlot>();
            b.ext.remove::<HeaderLine>();
        }
        return;
    };
    let header = ed
        .buffers
        .get(buf)
        .is_some_and(|b| folds_header(b.text()))
        .then(|| header_line(ed, buf, look.faces))
        .flatten();
    let Some(b) = ed.buffers.get_mut(buf) else {
        return;
    };
    if !lines::has_look(b) {
        b.ext.insert(LineLookSlot(look));
    }
    match header {
        Some(header) => b.ext.insert(header),
        None => b.ext.remove::<HeaderLine>(),
    };
}

pub(crate) fn side_font(ed: &mut Editor, buf: BufferId) {
    let (family, scale) = ned_core::view::side::font(ed);
    ned_core::view::side::apply_font(ed, buf, family, scale);
}

fn shown(ed: &Editor) -> Option<&Arc<ListingLook>> {
    ed.ext.get::<Shared>().map(|Shared(look)| look)
}

fn tree_look(ed: &Editor) -> Option<&Arc<ListingLook>> {
    ed.ext.get::<TreeShared>().map(|TreeShared(look)| look)
}

/// Virtual text misses the line tint, so decorations such as collapsed paths must apply it themselves.
pub(crate) fn mark_tint(ed: &Editor, mark: char) -> Option<FaceId> {
    shown(ed).map(|look| look.faces.mark(mark).0)
}

fn header_line(ed: &Editor, buf: BufferId, faces: Faces) -> Option<HeaderLine> {
    let d = buffer::state(ed, buf)?;
    if d.side {
        let root = d.root.file_name().map_or_else(
            || abbreviate_dir(&d.root),
            |name| format!("{}/", name.to_string_lossy()),
        );
        return Some(HeaderLine {
            left: StyledText::plain(&root, None),
            follow_text_scale: true,
            prose: ned_core::view::side::font(ed).0 == SideFamily::Prose,
            ..HeaderLine::default()
        });
    }
    let dir = format!(" {}", abbreviate_dir(&d.root));
    Some(HeaderLine {
        left: StyledText {
            faces: Arc::from([(1..offset(dir.len()), faces.header)]),
            text: Arc::from(dir),
        },
        end: header_summary(ed, buf, d, faces),
        face: Some(faces.header_line),
        follow_text_scale: true,
        ..HeaderLine::default()
    })
}

fn header_summary(ed: &Editor, buf: BufferId, d: &buffer::DirState, faces: Faces) -> Option<StyledText> {
    let counts = d.counts()?;
    if !opt(ed, buffer::HEADER_DETAILS, buf, ViewId::default()) {
        return None;
    }
    let flagged = counts.flagged;
    let mut pieces = vec![(counted(counts.files, "file", "files"), faces.dimmed)];
    if counts.dirs > 0 {
        pieces.push((counted(counts.dirs, "directory", "directories"), faces.dimmed));
    }
    if counts.marked > 0 {
        pieces.push((format!("{} marked", counts.marked), faces.marks[0].1));
    }
    if flagged > 0 {
        pieces.push((format!("{flagged} flagged"), faces.marks[1].1));
    }
    if let Some(free) = buffer::free_space(ed, buf) {
        let free = human_readable(free, SizeFlavor::Iec, " ");
        pieces.push((format!("{free} available"), faces.dimmed));
    }
    Some(header_end(pieces))
}

pub(crate) fn header_end(pieces: Vec<(String, FaceId)>) -> StyledText {
    let mut end = String::new();
    let mut spans = Vec::new();
    for (shown, face) in pieces {
        if !end.is_empty() {
            end.push_str("   ");
        }
        let from = offset(end.len());
        end.push_str(&shown);
        spans.push((from..offset(end.len()), face));
    }
    end.push(' ');
    StyledText {
        text: Arc::from(end),
        faces: Arc::from(spans),
    }
}

pub(crate) fn offset(at: usize) -> u32 {
    u32::try_from(at).unwrap_or(u32::MAX)
}

pub(crate) fn counted(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

fn leave_header(ed: &mut Editor, view: ViewId) {
    let Some(window) = ed.views.get(view) else {
        return;
    };
    let buf = window.buffer;
    let Some(b) = ed.buffers.get(buf).filter(|b| lines::has_look(b)) else {
        return;
    };
    let text = b.text();
    if !folds_header(text) || buffer::state(ed, buf).is_none() {
        return;
    }
    let header = text.line_range(0).end;
    let after = text.line_range(1).start;
    if window.sels.as_slice().iter().all(|s| s.head > header) {
        return;
    }
    // An export has its command on the line between the header and the first entry.
    let to = buffer::entries_on(ed, buf, 2, 3)
        .first()
        .map_or(after, |line| line.start + line.tag.name.start);
    if let Some(v) = ed.views.get_mut(view) {
        v.sels.update(|_, s| {
            if s.head <= header {
                s.head = to;
                s.goal = None;
            }
        });
    }
}

/// Move point while redisplay is held. Waiting for `view.visible_range` would leave it
/// on the hidden header in an export popup's first frame.
pub(crate) fn leave_headers(ed: &mut Editor, buf: BufferId) {
    let views: Vec<ViewId> = ed
        .views
        .iter()
        .filter(|(_, v)| v.buffer == buf)
        .map(|(view, _)| view)
        .collect();
    for view in views {
        leave_header(ed, view);
    }
}

struct LeaveHeader;

impl PostInvocationHook for LeaveHeader {
    fn after(&self, cx: &mut Cx<'_>, ended: &CommandEnd<'_>) {
        let inv = ended.inv;
        leave_header(cx.editor(), inv.view);
    }
}

fn visible_range(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if let Some(Value::Handle(Handle::View(view))) = args.get(1) {
        leave_header(cx.editor(), *view);
    }
    Ok(Value::Nil)
}

fn line_highlight_changed(cx: &mut Cx<'_>, _args: &[Value]) -> Result<Value, CmdError> {
    let ed = cx.editor();
    let on = opt(ed, LINE_HIGHLIGHT, BufferId::default(), ViewId::default());
    if let Some(Shared(look)) = ed.ext.get::<Shared>() {
        look.line_highlight.store(on, Ordering::Relaxed);
        look.epoch.fetch_add(1, Ordering::Relaxed);
    }
    let listings: Vec<BufferId> = buffer::all(ed).map(|(buf, _)| buf).collect();
    for buf in listings {
        refresh(ed, buf);
    }
    Ok(Value::Nil)
}

fn side_font_changed(cx: &mut Cx<'_>, _args: &[Value]) -> Result<Value, CmdError> {
    let ed = cx.editor();
    let prose = ned_core::view::side::font(ed).0 == SideFamily::Prose;
    if let Some(TreeShared(look)) = ed.ext.get::<TreeShared>() {
        look.prose.store(prose, Ordering::Relaxed);
        look.epoch.fetch_add(1, Ordering::Relaxed);
    }
    let trees: Vec<BufferId> = buffer::all(ed)
        .filter(|(_, d)| d.side)
        .map(|(buf, _)| buf)
        .collect();
    for buf in trees {
        refresh(ed, buf);
    }
    Ok(Value::Nil)
}

pub(crate) fn subscription(
    owner: ned_base::UnitId,
    kind: EventKind,
    scope: Scope,
    callback: fn(&mut Cx<'_>, &[Value]) -> Result<Value, CmdError>,
) -> Subscription {
    Subscription {
        id: SubId::default(),
        kind,
        priority: 0,
        scope,
        once: false,
        is_async: false,
        callback: Callback::Rust(Rc::new(callback)),
        owner,
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    let header = reg
        .editor()
        .reg
        .faces
        .id("dir-header")
        .ok_or_else(|| RegisterError::Invalid(Arc::from("the directory faces are not registered")))?;
    let fg = |fg: &str| palette_face(Some(fg), None);
    let bg = |bg: &str| palette_face(None, Some(bg));
    let tint_bar = |reg: &mut Registrar<'_>, name: &str, tint: &str, bar: &str| {
        (
            reg.face(&format!("dir-{name}-line"), bg(tint)),
            reg.face(&format!("dir-{name}-bar"), fg(bar)),
        )
    };
    let marks = [
        tint_bar(reg, "marked", "niagara0", "niagara2"),
        tint_bar(reg, "flagged", "bg-red-muted", "red"),
        tint_bar(reg, "mark-1", "bg-mark-1", "wisteria"),
        tint_bar(reg, "mark-2", "bg-mark-2", "green"),
        tint_bar(reg, "mark-3", "bg-mark-3", "quartz1"),
    ];
    let current = |reg: &mut Registrar<'_>, name: &str, colour: &str| {
        reg.face(
            name,
            FaceSpec {
                extend: Some(true),
                ..bg(colour)
            },
        )
    };
    let side = ned_core::view::side::style::faces(reg.editor());
    let faces = Faces {
        side,
        icon: reg.face("dir-icon", fg("fg-muted")),
        dimmed: reg.face("dir-dimmed", fg("quartz0")),
        muted: reg.face("dir-muted", fg("fg-muted")),
        header_line: reg.face("dir-header-line", FaceSpec::default()),
        header,
        marks,
        current: (
            current(reg, "dir-hl-line", "bg-yellow-faint"),
            current(reg, "dir-hl-line-inactive", "bg-yellow-fainter"),
        ),
        tree_name: {
            let variable = ensure_face(reg.editor(), VARIABLE_PITCH_FACE);
            reg.face(
                SIDE_NAME_FACE,
                FaceSpec {
                    inherit: smallvec::smallvec![variable],
                    ..FaceSpec::default()
                },
            )
        },
    };
    let prose = ned_core::view::side::font(reg.editor()).0 == SideFamily::Prose;
    let line_highlight = AtomicBool::new(opt(
        reg.editor(),
        LINE_HIGHLIGHT,
        BufferId::default(),
        ViewId::default(),
    ));
    reg.extension(TreeShared(Arc::new(ListingLook {
        faces,
        tree: true,
        line_highlight: AtomicBool::new(false),
        prose: AtomicBool::new(prose),
        epoch: AtomicU64::new(0),
    })));
    reg.extension(Shared(Arc::new(ListingLook {
        faces,
        tree: false,
        line_highlight,
        prose: AtomicBool::new(false),
        epoch: AtomicU64::new(0),
    })));
    reg.post_invocation(Rc::new(LeaveHeader));
    let owner = reg.unit();
    reg.on(subscription(
        owner,
        EventKind::ViewVisibleRange,
        Scope::ModeNamed(Arc::from(DIR_MODE)),
        visible_range,
    ));
    if let Some(id) = reg.editor().reg.options.id(LINE_HIGHLIGHT.name) {
        reg.on(subscription(
            owner,
            EventKind::OptionChanged(id),
            Scope::Global,
            line_highlight_changed,
        ));
    }
    for name in [
        ned_core::view::side::FONT_FAMILY.name,
        ned_core::view::side::FONT_SCALE.name,
    ] {
        if let Some(id) = reg.editor().reg.options.id(name) {
            reg.on(subscription(
                owner,
                EventKind::OptionChanged(id),
                Scope::Global,
                side_font_changed,
            ));
        }
    }
    Ok(())
}
