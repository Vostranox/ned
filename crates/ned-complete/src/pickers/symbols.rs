// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Project symbols from same-mode buffers and indexed files. A file tracked
//! through a buffer must appear only once.

use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::{BatchLimits, BufferId, CancelToken, FaceId, PickerId, Pos, Prio, UnitId, ViewId};
use ned_core::buffer::Role;
use ned_core::command::{Args, CmdResult, Invocation, cancellable};
use ned_core::list::files;
use ned_core::list::index::{FileRef, LocPos, Target};
use ned_core::project::ProjectRoot;
use ned_core::project::links::Member;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::TaskScope;
use ned_core::syntax::snippet::SnippetFaces;
use ned_core::{AsyncCx, CmdError, Cx, Editor};
use ned_display::Icon;
use smallvec::SmallVec;

use super::{command, project_root, visit};
use crate::inbuffer::item::ItemKind;
use crate::presenter::render::PATH_FACE;
use crate::preview::{self, Focus, Preview, TargetPreview};
use crate::session::{
    self, Choice, PickerContext, PickerDef, SearchPlace, SessionSpec, SortOrder, pick_named,
};
use crate::source::relay::{self, PartTags};
use crate::source::{Candidate, CandidateBatch, CandidateSink, Category, Source, SourceRequest};
use crate::symbol_index::{self, IndexedMember, Symbol, SymbolAt, SymbolIndex, SymbolSource};

pub const NAME: &str = "symbols";

pub(crate) const HISTORY: &str = "symbols";

pub trait SymbolsSource {
    fn name(&self) -> &str;

    fn applies(&self, ed: &Editor, buffer: BufferId) -> bool;

    /// Close `sink` when done. Ungrouped items inherit the buffer's title.
    /// A startup error leaves the other sources running.
    fn items(
        &self,
        cx: &mut Cx<'_>,
        buffer: BufferId,
        sink: CandidateSink,
        cancel: CancelToken,
    ) -> Result<(), CmdError>;
}

#[derive(Default)]
struct Sources(Vec<(UnitId, Rc<dyn SymbolsSource>)>);

fn sources(ed: &Editor) -> Vec<Rc<dyn SymbolsSource>> {
    ed.ext
        .get::<Sources>()
        .map(|s| {
            s.0.iter()
                .filter(|(unit, _)| ed.units.is_open(*unit))
                .map(|(_, source)| Rc::clone(source))
                .collect()
        })
        .unwrap_or_default()
}

pub fn define_symbols_source(
    reg: &mut Registrar<'_>,
    source: Rc<dyn SymbolsSource>,
) -> Result<(), RegisterError> {
    let name: Arc<str> = Arc::from(source.name());
    if sources(reg.editor()).iter().any(|s| s.name() == &*name) {
        return Err(RegisterError::Duplicate {
            what: "imenu source",
            name,
        });
    }
    let unit = reg.unit();
    let ed = reg.editor();
    ed.ext.get_or_default::<Sources>().0.push((unit, source));
    ed.units.record(
        unit,
        Box::new(move |cx| {
            if let Some(sources) = cx.editor().ext.get_mut::<Sources>() {
                sources
                    .0
                    .retain(|(owner, s)| *owner != unit || s.name() != &*name);
            }
        }),
    );
    Ok(())
}

const OTHER_ICON: Icon = Icon::new("symbol-misc", "\u{eb63}", "·");

const CONTAINER_GAP: &str = "  ";

#[derive(Clone, Debug, Default)]
pub struct ItemFaces {
    captures: Vec<(&'static str, FaceId)>,
    container: Option<FaceId>,
}

impl ItemFaces {
    pub fn of(ed: &mut Editor) -> ItemFaces {
        let mut captures = Vec::new();
        for capture in ItemKind::CAPTURES {
            if let Some(face) = SnippetFaces::capture(ed, capture) {
                captures.push((capture, face));
            }
        }
        ItemFaces {
            captures,
            container: ed.reg.faces.id(PATH_FACE),
        }
    }

    fn of_kind(&self, kind: Option<ItemKind>) -> Option<FaceId> {
        let capture = kind?.capture()?;
        self.captures
            .iter()
            .find(|(c, _)| *c == capture)
            .map(|&(_, face)| face)
    }

    pub fn candidate(&self, name: &str, kind: &str, detail: &str) -> Candidate {
        let kind = ItemKind::from_name(kind);
        let face = self.of_kind(kind);
        let mut text = name.to_owned();
        let mut styles = SmallVec::new();
        let span = |start: usize, end: usize| {
            u32::try_from(start).unwrap_or(u32::MAX)..u32::try_from(end).unwrap_or(u32::MAX)
        };
        if let Some(face) = face {
            styles.push((span(0, text.len()), face));
        }
        if !detail.is_empty() {
            text.push_str(CONTAINER_GAP);
            let start = text.len();
            text.push_str(detail);
            if let Some(dim) = self.container {
                styles.push((span(start, text.len()), dim));
            }
        }
        let candidate = Candidate::new(text)
            .with_icon(kind.map_or(OTHER_ICON, ItemKind::icon))
            .with_styles(styles);
        match face {
            Some(face) => candidate.with_icon_face(face),
            None => candidate,
        }
    }
}

/// A refresh replaces the whole slice. Keeping it identifies both the generation and the
/// original definition, even if several definitions have the same name.
#[derive(Clone)]
pub struct SymbolPick {
    outline: Arc<[Symbol]>,
    index: usize,
}

impl SymbolPick {
    fn original(&self) -> &Symbol {
        &self.outline[self.index]
    }

    fn resolve<'a>(&self, current: &'a Arc<[Symbol]>) -> Result<&'a Symbol, CmdError> {
        if Arc::ptr_eq(&self.outline, current) {
            return Ok(&current[self.index]);
        }
        let old = self.original();
        let same = |s: &&Symbol| s.name == old.name && s.kind == old.kind && s.container == old.container;
        let mut found = current.iter().filter(same);
        let one = found.next().ok_or(CmdError::Cancelled)?;
        if found.next().is_some() || self.outline.iter().filter(same).nth(1).is_some() {
            return Err(CmdError::Cancelled);
        }
        Ok(one)
    }
}

fn item(outline: &Arc<[Symbol]>, index: usize, faces: &ItemFaces) -> Candidate {
    let symbol = &outline[index];
    let mut row = faces
        .candidate(&symbol.name, &symbol.kind, &symbol.container.join("."))
        .with_target(target(symbol));
    row.symbol = Some(SymbolPick {
        outline: Arc::clone(outline),
        index,
    });
    row
}

/// LSP names can include context (`impl Display for Foo` on `Foo`), so their length
/// cannot determine the end offset.
pub fn target(symbol: &Symbol) -> Target {
    let (file, pos) = match &symbol.at {
        SymbolAt::Buffer { buffer, pos } => (FileRef::Buffer(*buffer), *pos),
        SymbolAt::File { path, pos } => (FileRef::Path(path.to_path_buf()), *pos),
    };
    let end = (symbol.source != SymbolSource::Lsp).then(|| LocPos::Byte(pos + symbol.name.len()));
    Target::Location {
        file,
        at: LocPos::Byte(pos),
        end,
    }
}

type Named = (BufferId, Arc<str>);

struct Listed {
    buffers: Vec<Named>,
    files: Vec<(Arc<str>, Arc<[Symbol]>)>,
}

struct Items {
    listed: Listed,
}

/// A visited file gets one stream. Its disk positions are usable only until the first edit or outline.
async fn buffer_outline(core: &AsyncCx, buffer: BufferId) -> Result<Arc<[Symbol]>, CmdError> {
    let disk = core.update(|cx| {
        let ed = cx.editor();
        ed.flush(buffer);
        SymbolIndex::of(ed).disk_outline(ed.buffers.get(buffer)?)
    })?;
    match disk {
        Some(symbols) => Ok(symbols),
        None => symbol_index::refresh(core, buffer).await,
    }
}

fn buffer_items(
    cx: &mut Cx<'_>,
    buffer: BufferId,
    (sink, faces): (CandidateSink, ItemFaces),
    cancel: CancelToken,
) {
    cx.spawn(TaskScope::Detached, "complete.imenu", move |core| {
        Box::pin(async move {
            match cancellable(&cancel, buffer_outline(&core, buffer)).await {
                Ok(Ok(symbols)) => {
                    let batch =
                        CandidateBatch((0..symbols.len()).map(|i| item(&symbols, i, &faces)).collect());
                    let _ = sink.push(batch).await;
                }
                Ok(Err(err)) => {
                    let _ = core.update(|cx| cx.editor().report_error("symbols", &err));
                }
                Err(_) => {}
            }
            sink.close();
        })
    });
}

/// A batch can end partway through a file.
struct FileBatches {
    files: std::vec::IntoIter<(Arc<str>, Arc<[Symbol]>)>,
    faces: ItemFaces,
    symbol: usize,
}

impl FileBatches {
    fn new(files: Vec<(Arc<str>, Arc<[Symbol]>)>, faces: ItemFaces) -> Self {
        Self {
            files: files.into_iter(),
            faces,
            symbol: 0,
        }
    }

    fn take(&mut self, cancel: &CancelToken) -> CandidateBatch {
        let size = BatchLimits::ITEMS.max_weight;
        let mut batch = Vec::with_capacity(size);
        while let Some((name, symbols)) = self.files.as_slice().first() {
            while self.symbol < symbols.len() {
                if batch.len() == size || cancel.is_cancelled() {
                    return CandidateBatch(batch);
                }
                batch.push(item(symbols, self.symbol, &self.faces).with_group(Arc::clone(name)));
                self.symbol += 1;
            }
            self.files.next();
            self.symbol = 0;
        }
        CandidateBatch(batch)
    }
}

/// All indexed files share one stream. Wait for space outside the pool so an earlier buffer's
/// outline can use the same CPU permit to finish parsing.
fn files_items(
    cx: &mut Cx<'_>,
    files: Vec<(Arc<str>, Arc<[Symbol]>)>,
    (sink, faces): (CandidateSink, ItemFaces),
    cancel: CancelToken,
) {
    let cpu = cx.services().cpu.clone();
    cx.spawn(TaskScope::Detached, "complete.imenu", move |_| {
        Box::pin(async move {
            let mut batches = FileBatches::new(files, faces);
            while !batches.files.as_slice().is_empty() {
                let making = cpu.run(Prio::Interactive, cancel.clone(), move |token| {
                    let batch = batches.take(token);
                    (batches, batch)
                });
                let Ok((rest, batch)) = making.await else {
                    break;
                };
                batches = rest;
                if batch.0.is_empty() || cancel.is_cancelled() {
                    break;
                }
                if !matches!(cancellable(&cancel, sink.push(batch)).await, Ok(Ok(()))) {
                    break;
                }
            }
            sink.close();
        })
    });
}

impl Source for Items {
    fn name(&self) -> &str {
        NAME
    }

    fn category(&self) -> Category {
        Category::Location
    }

    fn start(&self, cx: &mut Cx<'_>, req: SourceRequest, sink: CandidateSink) -> Result<(), CmdError> {
        let all = sources(cx.editor());
        let mut extra = Vec::new();
        for (buffer, name) in &self.listed.buffers {
            for source in all.iter().filter(|s| s.applies(cx.editor(), *buffer)) {
                extra.push((*buffer, Arc::clone(name), Rc::clone(source)));
            }
        }
        let group = |name: &Arc<str>| PartTags {
            group: Some(Arc::clone(name)),
            narrow: None,
        };
        let files = !self.listed.files.is_empty();
        // One stream covers all indexed files, so each row supplies its own group.
        let ungrouped = PartTags {
            group: None,
            narrow: None,
        };
        let tags = (self.listed.buffers.iter().map(|(_, name)| group(name)))
            .chain(extra.iter().map(|(_, name, _)| group(name)))
            .chain(files.then_some(ungrouped))
            .collect();
        let mut sinks = relay::open(cx, sink, tags).into_iter();
        let faces = ItemFaces::of(cx.editor());
        for ((buffer, _), sink) in self.listed.buffers.iter().zip(sinks.by_ref()) {
            buffer_items(cx, *buffer, (sink, faces.clone()), req.cancel.clone());
        }
        for ((buffer, _, source), sink) in extra.into_iter().zip(sinks.by_ref()) {
            if let Err(err) = source.items(cx, buffer, sink.clone(), req.cancel.clone()) {
                sink.close();
                cx.editor().report_error(source.name(), &err);
            }
        }
        if let Some(sink) = sinks.next() {
            files_items(cx, self.listed.files.clone(), (sink, faces), req.cancel.clone());
        }
        Ok(())
    }
}

/// Previewing an unvisited file must not count as a visit.
/// Restore the origin window only if it still shows our preview.
struct Jump {
    view: ViewId,
    saved: RefCell<Option<Saved>>,
}

pub fn preview(view: ViewId) -> Rc<dyn Preview> {
    Rc::new(Jump {
        view,
        saved: RefCell::new(None),
    })
}

struct Saved {
    window: preview::SavedWindow,
    /// Edits move point without writing a new selection. Navigation writes one.
    previewed: Option<(BufferId, u64, u64)>,
    pane: bool,
}

impl Preview for Jump {
    fn quick(&self, _candidate: &Candidate) -> bool {
        true
    }

    fn in_place(&self) -> bool {
        true
    }

    fn show(&self, cx: &mut Cx<'_>, session: PickerId, candidate: &Candidate) -> Result<(), CmdError> {
        TargetPreview.show(cx, session, candidate)?;
        let Some(Target::Location { file, at, .. }) = &candidate.target else {
            return Ok(());
        };
        let at = *at;
        let ed = cx.editor();
        let mut saved = self.saved.borrow_mut();
        if saved.is_none() {
            let Some(window) = preview::SavedWindow::capture(ed, self.view) else {
                return Ok(());
            };
            *saved = Some(Saved {
                window,
                previewed: None,
                pane: false,
            });
        }
        let buffer = match file {
            FileRef::Buffer(buffer) => *buffer,
            FileRef::Path(path) => match ed.buffers.visiting(path) {
                Some(buffer) => buffer,
                None => {
                    if let Some(saved) = saved.as_mut() {
                        if !saved.pane {
                            preview::attach(cx, self.view);
                            saved.pane = true;
                        }
                        saved.previewed = None;
                    }
                    preview::follow(cx, self.view, Some(path), Focus::At(at));
                    return Ok(());
                }
            },
        };
        if let Some(saved) = saved.as_mut().filter(|s| s.pane) {
            saved.pane = false;
            preview::detach_with(cx, self.view, |ed| visit::show(ed, self.view, buffer))?;
        } else {
            visit::show(cx.editor(), self.view, buffer)?;
        }
        let ed = cx.editor();
        ed.flush(buffer);
        let Some(b) = ed.buffers.get(buffer) else {
            return Ok(());
        };
        let at = ned_core::list::target::byte_of(b.text(), at);
        if let Some(v) = ed.views.get_mut(self.view) {
            let primary = v.sels.primary_index();
            v.sels.set(primary, ned_text::Selection::at(at));
        }
        if let Some(saved) = saved.as_mut() {
            saved.previewed = selection(ed, self.view);
        }
        preview::place(ed, self.view, at);
        Ok(())
    }

    fn clear(&self, cx: &mut Cx<'_>, session: PickerId) {
        TargetPreview.clear(cx, session);
        let Some(saved) = self.saved.borrow_mut().take() else {
            return;
        };
        if saved.pane {
            saved.window.detach(cx, self.view);
        } else if saved.previewed.is_some() && selection(cx.editor(), self.view) == saved.previewed {
            saved.window.restore(cx.editor(), self.view);
        }
    }
}

fn selection(ed: &mut Editor, view: ViewId) -> Option<(BufferId, u64, u64)> {
    let buffer = ned_core::view::flushed_buffer_of(ed, view).ok()?;
    let sels = &ed.views.get(view)?.sels;
    Some((buffer, sels.generation(), sels.writes()))
}

/// The origin always qualifies, even for pages such as a manual page.
fn same_mode(ed: &Editor, ctx: &PickerContext, root: Option<&ProjectRoot>) -> Listed {
    let mut listed = Listed {
        buffers: Vec::new(),
        files: Vec::new(),
    };
    let Some(origin) = ed.buffers.get(ctx.buffer) else {
        return listed;
    };
    let provider = ed.ext.get::<IndexedMember>();
    let indexed = |path: &Path| {
        root.is_some_and(|r| {
            provider.map_or_else(
                || path.starts_with(&r.dir),
                |member| (member.contains)(ed, &r.dir, path),
            )
        })
    };
    let members = root.map(|r| IndexedMember::buffers(ed, &r.dir, indexed));
    listed.buffers = ed
        .buffers
        .iter()
        .filter(|(id, b)| {
            b.major == origin.major
                && (*id == ctx.buffer || matches!(b.props.role, Role::File | Role::Scratch))
        })
        .filter_map(|(id, b)| {
            let member = match &members {
                Some(member) if id != ctx.buffer => member(id)?,
                _ => Member::Own,
            };
            Some((id, title(b.name(), member)))
        })
        .collect();
    listed.buffers.sort_by(|a, b| a.1.cmp(&b.1));
    let language = ned_core::syntax::languages::mode_language(ed, origin.major);
    if let (Some(root), Some(language)) = (root, language) {
        listed.files = SymbolIndex::of(ed)
            .files_matching(language, indexed)
            .into_iter()
            .map(|(path, symbols)| {
                let shown = ned_platform::path::shown(path.strip_prefix(&root.dir).unwrap_or(&path));
                (Arc::from(shown), symbols)
            })
            .collect();
    }
    listed
}

fn title(name: &Arc<str>, member: Member) -> Arc<str> {
    match member {
        Member::Own => Arc::clone(name),
        Member::Linked => Arc::from(format!("{name} (linked)")),
        Member::External => Arc::from(format!("{name} (external)")),
    }
}

fn label(buffers: usize, files: usize, project: Option<&str>) -> String {
    let plural = |n: usize| if n == 1 { "" } else { "s" };
    let mut counts = format!("{buffers} buffer{}", plural(buffers));
    if files > 0 {
        counts.push_str(&format!(", {files} file{}", plural(files)));
    }
    match project {
        Some(name) => format!("Go to item ({counts}, Project {name}): "),
        None => format!("Go to item ({counts}): "),
    }
}

fn build(cx: &mut Cx<'_>, ctx: &PickerContext) -> Result<SessionSpec, CmdError> {
    let root = IndexedMember::root(cx.editor(), &ctx.dir);
    let listed = same_mode(cx.editor(), ctx, root.as_ref());
    let prompt = label(
        listed.buffers.len(),
        listed.files.len(),
        root.as_ref().map(|r| r.name.as_ref()),
    );
    let place = match root {
        Some(root) => Some(SearchPlace::Dirs(vec![root.dir])),
        None => match listed.buffers.as_slice() {
            [(_, name)] => Some(SearchPlace::Buffer(Arc::clone(name))),
            _ => None,
        },
    };
    Ok(SessionSpec {
        place,
        sort: SortOrder::Store,
        require_match: true,
        // Wait for input before previewing a possibly different buffer.
        starts_unselected: true,
        history: Some(Arc::from(HISTORY)),
        icons: true,
        // From a window that keeps its buffer (the dir side tree) the jumps go to the main window.
        preview: Some(preview(
            ned_core::view::side::kept(cx.editor(), ctx.view).unwrap_or(ctx.view),
        )),
        ..SessionSpec::new(prompt, Rc::new(Items { listed }))
    })
}

/// The watcher may have replaced the file's outline. A buffer can also have newer edits
/// than the watcher saw, or the file can change while it opens.
async fn jump_file(
    core: &AsyncCx,
    inv: &Invocation,
    path: &Path,
    at: LocPos,
    pick: Option<&SymbolPick>,
) -> CmdResult {
    let indexed = if let Some(pick) = pick
        && let Some((_, current)) = core.read(|r| SymbolIndex::of(r.editor()).file(path, None))?
    {
        let SymbolAt::File { pos, .. } = pick.resolve(&current)?.at else {
            return Err(CmdError::Cancelled);
        };
        Some(pos)
    } else {
        None
    };
    let view = visit::begin_jump(core, inv)?;
    let buffer = ned_core::files::visit::find_at(core, view, path, None, &inv.cancel).await?;
    let at = if let Some(pick) = pick {
        let name = &pick.original().name;
        let checked = core.update(|cx| {
            let ed = cx.editor();
            ed.flush(buffer);
            let b = ed.buffers.get(buffer)?;
            indexed.filter(|&pos| {
                !b.modified()
                    && b.text()
                        .get_slice(pos..pos + name.len())
                        .is_some_and(|s| s.to_cow() == name.as_ref())
            })
        })?;
        let pos = match checked {
            Some(pos) => pos,
            None => {
                let current = cancellable(&inv.cancel, symbol_index::refresh(core, buffer)).await??;
                let SymbolAt::Buffer { pos, .. } = pick.resolve(&current)?.at else {
                    return Err(CmdError::Cancelled);
                };
                pos
            }
        };
        LocPos::Byte(pos)
    } else {
        at
    };
    core.update(|cx| visit::place(cx.editor(), view, buffer, at))?;
    Ok(())
}

async fn accept(core: &AsyncCx, inv: &Invocation, row: Candidate) -> CmdResult {
    match (row.target, row.symbol) {
        (
            Some(Target::Location {
                file: FileRef::Path(path),
                at,
                ..
            }),
            pick,
        ) => jump_file(core, inv, &path, at, pick.as_ref()).await,
        (
            Some(Target::Location {
                file: FileRef::Buffer(buffer),
                ..
            }),
            Some(pick),
        ) => {
            if core.read(|r| r.editor().buffers.get(buffer).is_none())? {
                return Err(CmdError::user("The buffer was killed"));
            }
            let current = cancellable(&inv.cancel, symbol_index::refresh(core, buffer)).await??;
            visit::jump(core, inv, &target(pick.resolve(&current)?)).await
        }
        (Some(target), _) => visit::jump(core, inv, &target).await,
        (None, _) => Ok(()),
    }
}

fn pick_project(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        // Finding the root caches it for the build.
        let (_, asker) = project_root(&core, &inv).await?;
        match pick_named(&core, asker, NAME).await? {
            Choice::Candidate(row) => accept(&core, &inv, row).await,
            _ => Ok(()),
        }
    })
}

struct ListFiles;

impl SymbolsSource for ListFiles {
    fn name(&self) -> &str {
        "list-files"
    }

    fn applies(&self, ed: &Editor, buffer: BufferId) -> bool {
        files::has_files(ed, buffer)
    }

    fn items(
        &self,
        cx: &mut Cx<'_>,
        buffer: BufferId,
        sink: CandidateSink,
        _: CancelToken,
    ) -> Result<(), CmdError> {
        let at = |pos: Pos| Target::Location {
            file: FileRef::Buffer(buffer),
            at: LocPos::Byte(pos),
            end: None,
        };
        let files = files::files(cx.editor(), buffer);
        let batch = files
            .iter()
            .zip(counts(&files))
            .map(|(file, count)| {
                Candidate::new(Arc::clone(&file.name))
                    .with_annotation(count)
                    .with_target(at(file.start))
            })
            .collect();
        cx.spawn(TaskScope::Detached, "complete.imenu", move |_| {
            Box::pin(async move {
                let _ = sink.push(CandidateBatch(batch)).await;
                sink.close();
            })
        });
        Ok(())
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    session::define_picker(
        reg,
        PickerDef {
            name: Arc::from(NAME),
            build: Rc::new(build),
        },
    )?;
    command(
        reg,
        "symbol.pick_project",
        "Go to a definition in the buffers of this major mode in the current project.",
        pick_project,
    )?;
    define_symbols_source(reg, Rc::new(ListFiles))
}

fn counts(files: &[files::ListFile]) -> Vec<String> {
    let digits = |file: &files::ListFile| file.matches.to_string().len();
    let widest = files.iter().map(digits).max().unwrap_or(0);
    files
        .iter()
        .map(|file| format!("{}{}", " ".repeat(widest - digits(file)), file.count()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancelling_a_symbol_preview_follows_edits_but_respects_navigation() {
        let mut h = ned_app::headless::Harness::new(Default::default()).expect("editor");
        h.type_text("one two");
        h.update(|cx| {
            let ed = cx.editor();
            let view = ed.focused_view(ed.focused_frame().expect("frame")).expect("view");
            let buffer = ed.views[view].buffer;
            let row = Candidate::new("two").with_target(Target::Location {
                file: FileRef::Buffer(buffer),
                at: LocPos::Byte(4),
                end: None,
            });
            let jump = preview(view);
            let id = PickerId::default();
            jump.show(cx, id, &row).expect("preview");
            cx.edit(buffer).expect("edit").insert(0, "x\n").expect("line");
            jump.clear(cx, id);
            assert_eq!(cx.editor().views[view].sels.primary().head, 9);
            jump.show(cx, id, &row).expect("preview");
            cx.editor().views[view].sels.set(0, ned_text::Selection::at(1));
            jump.clear(cx, id);
            assert_eq!(cx.editor().views[view].sels.primary().head, 1);
        });
    }

    fn defined(path: &str, names: &[&str]) -> (Arc<str>, Arc<[Symbol]>) {
        let file: Arc<std::path::Path> = Arc::from(std::path::Path::new(path));
        let symbols = names
            .iter()
            .enumerate()
            .map(|(i, name)| Symbol {
                name: Arc::from(*name),
                kind: Arc::from("function"),
                container: Arc::from(Vec::new()),
                at: SymbolAt::File {
                    path: Arc::clone(&file),
                    pos: i * 10,
                },
                source: SymbolSource::Indexed,
            })
            .collect();
        (Arc::from(path), symbols)
    }

    #[test]
    fn a_changed_outline_must_identify_the_pick_uniquely() {
        let outline = |names: &[&str]| defined("a.rs", names).1;
        let original = outline(&["f"]);
        let both = outline(&["f", "f"]);
        let pick = SymbolPick {
            outline: original.clone(),
            index: 0,
        };
        assert!(pick.resolve(&outline(&["g"])).is_err());
        assert!(pick.resolve(&both).is_err());
        let second = SymbolPick {
            outline: both.clone(),
            index: 1,
        };
        assert!(second.resolve(&original).is_err());
        assert!(std::ptr::eq(
            second.resolve(&both).expect("same outline"),
            &both[1]
        ));
    }

    #[test]
    fn indexed_files_waiting_for_a_buffer_leave_the_cpu_to_it() {
        let mut h = ned_app::headless::Harness::new(ned_app::headless::HarnessOpts {
            cpu: Some(ned_base::PoolConfig {
                cpu_permits: 1,
                io_workers: 1,
            }),
            ..Default::default()
        })
        .expect("editor");
        let size = BatchLimits::ITEMS.max_weight;
        let files = vec![defined("src/a.rs", &vec!["item"; 3 * size])];
        let cpu = h.core().services().cpu.clone();
        let (outline, mut rows) = h.update(|cx| {
            let (out, rows) = crate::source::collect::start(cx, "test", false);
            let mut parts = relay::open(cx, out, vec![PartTags::default(); 2]).into_iter();
            let (outline, indexed) = (parts.next().expect("a part"), parts.next().expect("a part"));
            let quit = CancelToken::never();
            files_items(cx, files, (indexed, ItemFaces::default()), quit);
            (outline, rows)
        });
        // Harness::update runs until the pool is idle. The relay still waits for the first part.
        let parse = h.run("parse", |_| {
            cpu.run(Prio::Background, CancelToken::never(), |_| ())
        });
        assert!(matches!(parse, Some(Ok(()))), "the parse gets the shared permit");
        outline.close();
        h.settle();
        assert_eq!(rows.try_recv().expect("both parts ended").len(), 3 * size);
    }

    #[test]
    fn cancelling_indexed_files_stops_a_push_waiting_for_space() {
        let mut h = ned_app::headless::Harness::new(Default::default()).expect("editor");
        let size = BatchLimits::ITEMS.max_weight;
        let files = vec![defined("src/a.rs", &vec!["item"; size + 1])];
        let (sink, rows) = ned_base::batch_channel(BatchLimits::ITEMS, Arc::new(|| {}));
        let quit = CancelToken::detached();
        h.update(|cx| files_items(cx, files, (sink.clone(), ItemFaces::default()), quit.clone()));
        assert!(
            rows.has_pending() && !sink.is_closed(),
            "the second batch is waiting"
        );
        quit.cancel();
        h.settle();
        assert!(sink.is_closed(), "the producer stops without a reader");
        assert_eq!(rows.take().expect("first batch").0.len(), size);
        assert!(rows.is_finished());
    }
}
