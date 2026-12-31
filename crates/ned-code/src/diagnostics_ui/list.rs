// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Keep `line:col` in the list text for copying and searching. Display it in the gutter
//! so wrapped messages align under their first word.

use std::borrow::Cow;
use std::fmt::Write as _;
use std::ops::Range;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, ColumnUnit, FaceId, KeymapId, ModeId, ViewId};
use ned_core::buffer::provider::{BufferProvider, Refresh};
use ned_core::buffer::{BufferKind, BufferSpec};
use ned_core::decor::{self, icon::buffer_icon};
use ned_core::diagnostics::{DiagSnapshot, Diagnostic, Severity, map};
use ned_core::edit::{Caps, Origin};
use ned_core::face::{ensure_face, register_pill};
use ned_core::files::relative_path;
use ned_core::list::{FileRef, Item, ItemKind, LocPos, Target, look, target};
use ned_core::mode::{ModeDef, ModeKind, activate};
use ned_core::project::{links::Members, root::find_root};
use ned_core::redisplay::view::LabelGutter;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::value::Value;
use ned_core::view::view::WORD_WRAP;
use ned_core::view::{DisplayAction, DisplayParams, display_buffer};
use ned_core::{AsyncCx, CmdError, CmdResult, Cx, Editor};
use ned_text::{DecorKind, Decoration, HistoryPolicy, Selection, SelectionSet, StyledText, Text};

use rustc_hash::FxHashMap;

use super::{Faces, faces, icon};

pub const MODE: &str = "diagnostic-list";

pub const BUFFER: &str = "lsp-diagnostics";
const KIND: &str = "lsp-diagnostics";

#[derive(Clone)]
struct ListScope {
    source: BufferId,
    dir: PathBuf,
    project: bool,
}

type Entry = (BufferId, Arc<[Diagnostic]>);

impl ListScope {
    fn entries(&self, ed: &Editor, snapshot: &DiagSnapshot) -> Vec<Entry> {
        let project = self.project.then(|| Members::of(ed, &self.dir));
        snapshot
            .buffers
            .iter()
            .filter(|(id, _)| {
                *id == self.source
                    || (ed.buffers.get(*id).is_some_and(|b| b.file.is_some())
                        && project.as_ref().is_some_and(|p| p.member(*id).is_some()))
            })
            .cloned()
            .collect()
    }
}

#[derive(Clone)]
struct FileGroup {
    /// Includes the header, so the first diagnostic is at offset one.
    lines: Range<u32>,
    diagnostics: Arc<[Diagnostic]>,
    order: Arc<[usize]>,
    gutter: u32,
    version: ned_base::Version,
}

struct ListSource {
    scope: ListScope,
    rendered: FxHashMap<BufferId, FileGroup>,
    version: Option<u64>,
}

impl ListSource {
    /// Unrelated publications must preserve list items and locus state.
    fn same_diagnostics(&self, entries: &[Entry]) -> bool {
        entries.len() == self.rendered.len()
            && entries.iter().all(|(id, current)| {
                self.rendered
                    .get(id)
                    .is_some_and(|g| Arc::ptr_eq(current, &g.diagnostics))
            })
    }
}

/// Adding or removing files can reorder headers, so only splice rows for an unchanged file set.
fn changed_span(old: &FxHashMap<BufferId, FileGroup>, entries: &[Entry]) -> Option<Range<u32>> {
    if old.len() != entries.len() {
        return None;
    }
    let mut span: Option<Range<u32>> = None;
    for (id, diagnostics) in entries {
        let group = old.get(id)?;
        if !Arc::ptr_eq(&group.diagnostics, diagnostics) {
            span = Some(match span {
                Some(rows) => rows.start.min(group.lines.start)..rows.end.max(group.lines.end),
                None => group.lines.clone(),
            });
        }
    }
    span
}

struct ListProvider;

impl BufferProvider for ListProvider {
    fn refresh(
        &self,
        cx: AsyncCx,
        buf: BufferId,
        why: Refresh,
    ) -> LocalBoxFuture<'static, Result<(), CmdError>> {
        Box::pin(async move { cx.update(|cx| render(cx, buf, why))? })
    }

    fn describe(&self) -> Cow<'static, str> {
        Cow::Borrowed("the diagnostics list")
    }
}

#[derive(Clone, Copy)]
struct ListStyle {
    diagnostics: Faces,
    directory: FaceId,
    name: FaceId,
    icon: FaceId,
    position: FaceId,
    number: FaceId,
    chips: [(Severity, FaceId); 4],
}

impl ListStyle {
    fn register(reg: &mut Registrar<'_>) -> Self {
        let ed = reg.editor();
        Self {
            diagnostics: faces(ed),
            directory: ensure_face(ed, look::DIR_FACE),
            name: ensure_face(ed, look::NAME_FACE),
            icon: ensure_face(ed, "list-table-icon"),
            position: ensure_face(ed, look::NUMBER_FACE),
            number: ensure_face(ed, look::COUNT_FACE),
            chips: [
                (Severity::Error, "red", "tint-red-25"),
                (Severity::Warning, "yellow", "tint-yellow-25"),
                (Severity::Info, "niagara2", "tint-niagara2-25"),
                (Severity::Hint, "niagara2", "tint-niagara2-25"),
            ]
            .map(|(level, fg, bg)| {
                let name = format!("diagnostic-count-{}", level.name());
                (level, register_pill(reg, &name, fg, bg, false))
            }),
        }
    }
}

#[derive(Default)]
struct Listing {
    text: String,
    items: Vec<(Range<usize>, Item)>,
    decorations: Vec<Decoration>,
    groups: FxHashMap<BufferId, FileGroup>,
}

impl Listing {
    fn build(ed: &mut Editor, entries: Vec<Entry>, scope: &ListScope, style: &ListStyle) -> Self {
        let mut groups = Vec::with_capacity(entries.len());
        for (source, diagnostics) in entries {
            ed.flush(source);
            if let Some(b) = ed.buffers.get(source) {
                let path = b.file.as_ref().map_or_else(
                    || b.name().to_string(),
                    |file| ned_platform::path::shown(&relative_path(&scope.dir, &file.path)).into_owned(),
                );
                groups.push((
                    path,
                    source,
                    buffer_icon(b),
                    b.text().clone(),
                    b.version(),
                    diagnostics,
                ));
            }
        }
        groups.sort_by(|a, b| a.0.cmp(&b.0));
        let mut listing = Listing::default();
        let mut header = 0;
        for (path, source, file_icon, text, version, diags) in groups {
            if header > 0 {
                listing.text.push('\n');
                header += 1;
            }
            listing.heading(&one_line(&path), file_icon.glyph, &diags, style);
            let mut order = Vec::with_capacity(diags.len());
            let mut gutter = 0;
            for (line, col, i) in sorted_rows(&text, &diags) {
                order.push(i);
                let position = format!("{line}:{col}");
                gutter = gutter.max(position.len() as u32 + 1);
                listing.row(source, &position, &diags[i], style);
            }
            let end = header + 1 + diags.len() as u32;
            listing.groups.insert(
                source,
                FileGroup {
                    lines: header..end,
                    diagnostics: diags,
                    order: order.into(),
                    gutter,
                    version,
                },
            );
            header = end;
        }
        if listing.items.is_empty() {
            let empty = if scope.project {
                "No diagnostics in open files"
            } else {
                "No diagnostics"
            };
            listing.styled(empty, style.diagnostics.shadow);
            listing.text.push('\n');
        }
        listing
    }

    fn styled(&mut self, text: &str, face: FaceId) {
        let start = self.text.len();
        self.text.push_str(text);
        if start < self.text.len() {
            self.decorations
                .push(Decoration::highlight(start..self.text.len(), face));
        }
    }

    fn heading(&mut self, path: &str, file_icon: &str, diags: &[Diagnostic], style: &ListStyle) {
        self.styled(file_icon, style.icon);
        self.text.push(' ');
        for (range, face) in look::file_heading(path, style.directory, style.name) {
            self.styled(&path[range], face);
        }
        for (severity, chip) in style.chips {
            let count = diags.iter().filter(|d| d.severity == severity).count();
            if count == 0 {
                continue;
            }
            self.text.push(' ');
            let start = self.text.len();
            self.text.push(' ');
            self.styled(icon(severity).glyph, style.diagnostics.level(severity).word);
            self.text.push(' ');
            self.styled(&count.to_string(), style.number);
            self.text.push(' ');
            self.decorations.push(Decoration {
                kind: DecorKind::Underlay { face: chip },
                ..Decoration::highlight(start..self.text.len(), chip)
            });
        }
        self.text.push('\n');
    }

    fn row(&mut self, source: BufferId, position: &str, d: &Diagnostic, style: &ListStyle) {
        let start = self.text.len();
        let _ = write!(self.text, "{} {position}  ", d.severity.name());
        // Message items already paint their severity icon in the left fringe.
        self.decorations.push(Decoration {
            kind: DecorKind::Gutter {
                text: StyledText::plain(position, Some(style.position)),
            },
            ..Decoration::highlight(start..start, style.position)
        });
        self.decorations.push(Decoration {
            kind: DecorKind::Conceal { replacement: None },
            ..Decoration::highlight(start..self.text.len(), style.position)
        });
        self.text.push_str(&super::annotate::summary_message(d));
        let tail = self.text.len();
        let source_name = d.source.trim();
        let code = d.code.as_deref().map(str::trim).filter(|c| !c.is_empty());
        if !source_name.is_empty() || code.is_some() {
            self.text.push_str("  ");
            self.text.push_str(&one_line(source_name));
            if let Some(code) = code {
                let _ = write!(self.text, "[{}]", one_line(code));
            }
            self.decorations.push(Decoration::highlight(
                tail..self.text.len(),
                style.diagnostics.shadow,
            ));
        }
        self.items.push((
            start..self.text.len(),
            Item::new(ItemKind::Message { severity: d.severity }).with_target(Target::Location {
                file: FileRef::Buffer(source),
                at: LocPos::Byte(d.range.start),
                end: Some(LocPos::Byte(d.range.end)),
            }),
        ));
        self.text.push('\n');
    }
}

/// Embedded newlines in a path or checker identifier must not create list rows.
fn one_line(value: &str) -> Cow<'_, str> {
    if value.contains(['\n', '\r']) {
        Cow::Owned(value.replace('\r', "\\r").replace('\n', "\\n"))
    } else {
        Cow::Borrowed(value)
    }
}

fn sorted_rows(text: &Text, diagnostics: &[Diagnostic]) -> Vec<(u32, u32, usize)> {
    let mut rows: Vec<_> = diagnostics
        .iter()
        .enumerate()
        .map(|(i, d)| {
            let (line, col) = text.to_line_col(d.range.start, ColumnUnit::Char);
            (line + 1, col + 1, i)
        })
        .collect();
    rows.sort_by_key(|(line, col, d)| (*line, *col, std::cmp::Reverse(diagnostics[*d].severity)));
    rows
}

fn list_buffer(cx: &mut Cx<'_>, scope: ListScope) -> Result<BufferId, CmdError> {
    let ed = cx.editor();
    let list = match ed.singleton(KIND) {
        Some(list) => list,
        None => {
            let list = ed.create_singleton(BufferSpec {
                history: HistoryPolicy::None,
                ..BufferSpec::new(BUFFER, BufferKind::Special)
                    .tool(KIND)
                    .in_dir(scope.dir.clone())
            });
            if let Some(buffer) = ed.buffers.get_mut(list) {
                buffer.provider = Some(Rc::new(ListProvider));
                buffer.items.set_locus(true);
            }
            let mode = ned_core::mode::named(cx.editor(), MODE)
                .ok_or_else(|| CmdError::user("The diagnostic-list mode is not defined"))?;
            activate::set_major(cx, list, mode).map_err(|e| CmdError::user(e.to_string()))?;
            list
        }
    };
    if let Some(buffer) = cx.editor().buffers.get_mut(list) {
        buffer.dir.clone_from(&scope.dir);
        buffer.ext.insert(ListSource {
            scope,
            rendered: FxHashMap::default(),
            version: None,
        });
    }
    Ok(list)
}

fn render(cx: &mut Cx<'_>, list: BufferId, why: Refresh) -> CmdResult {
    let ed = cx.editor();
    let snapshot = map::current(ed);
    let source = ed
        .buffers
        .get(list)
        .and_then(|b| b.ext.get::<ListSource>())
        .ok_or_else(|| CmdError::user("This list has no source"))?;
    if why == Refresh::Watch && source.version == Some(snapshot.version) {
        return Ok(());
    }
    let entries = source.scope.entries(ed, &snapshot);
    if why == Refresh::Watch && source.same_diagnostics(&entries) {
        if let Some(state) = ed
            .buffers
            .get_mut(list)
            .and_then(|b| b.ext.get_mut::<ListSource>())
        {
            state.version = Some(snapshot.version);
        }
        return Ok(());
    }
    let changed = (why == Refresh::Watch)
        .then(|| changed_span(&source.rendered, &entries))
        .flatten();
    let mut groups = source.rendered.clone();
    let entries = if let Some(rows) = &changed {
        entries
            .into_iter()
            .filter(|(id, _)| rows.contains(&groups[id].lines.start))
            .collect()
    } else {
        groups.clear();
        entries
    };
    let scope = source.scope.clone();
    let style = *ed
        .ext
        .get::<ListStyle>()
        .ok_or_else(|| CmdError::user("Missing diagnostics list faces"))?;
    let mut listing = Listing::build(ed, entries, &scope, &style);
    ed.flush(list);
    let buffer = ed
        .buffers
        .get(list)
        .ok_or_else(|| CmdError::user("The diagnostics list was killed"))?;
    let text = buffer.text();
    let mut bytes = 0..text.len();
    let mut old_keys = Vec::new();
    if let Some(rows) = changed.as_ref() {
        bytes = text.line_range(rows.start).start..text.line_range(rows.end).start;
        old_keys = rows
            .clone()
            .filter_map(|line| buffer.items.at(text.line_range(line).start))
            .collect();
        let new_height = listing.groups.values().map(|g| g.lines.end).max().unwrap_or(0);
        for group in groups.values_mut().filter(|g| g.lines.start >= rows.end) {
            group.lines = group.lines.start - (rows.end - rows.start) + new_height
                ..group.lines.end - (rows.end - rows.start) + new_height;
        }
        for group in listing.groups.values_mut() {
            group.lines = group.lines.start + rows.start..group.lines.end + rows.start;
        }
        for (range, _) in &mut listing.items {
            *range = range.start + bytes.start..range.end + bytes.start;
        }
        for d in &mut listing.decorations {
            d.range = d.range.start + bytes.start..d.range.end + bytes.start;
        }
    }
    // The store already mapped these ranges through the edits since the last render.
    target::release_anchors(ed, list, |id| {
        changed.is_none() || listing.groups.contains_key(&id)
    });
    groups.extend(listing.groups);
    let points = points_after_refresh(ed, list, &groups);
    cx.edit_with(list, Origin::Provider, Caps::WRITABLE | Caps::NO_UNDO)
        .and_then(|mut tx| tx.replace(bytes.clone(), &listing.text))
        .map_err(|e| CmdError::user(e.to_string()))?;
    let ed = cx.editor();
    let ns = decor::namespace(ed, KIND);
    if changed.is_some()
        && let Some(buffer) = ed.buffers.get_mut(list)
    {
        // Remove the displaced rows before flushing maps their old ranges through the splice.
        let derived = buffer.derived();
        derived.items.remove_many(&old_keys);
        derived.decor.replace(ns, Some(bytes), Vec::new());
    }
    ed.flush(list);
    keep_rows(ed, list, points);
    let buffer = ed
        .buffers
        .get_mut(list)
        .ok_or_else(|| CmdError::user("The diagnostics list was killed"))?;
    let gutter = groups.values().map(|g| g.gutter).max().unwrap_or(0);
    buffer.ext.insert(ListSource {
        scope,
        rendered: groups,
        version: Some(snapshot.version),
    });
    buffer.ext.insert(LabelGutter(gutter));
    let derived = buffer.derived();
    if changed.is_some() {
        derived.items.insert_many(listing.items);
        derived.decor.extend(ns, listing.decorations);
    } else {
        derived.items.replace_all(listing.items);
        derived.decor.replace(ns, None, listing.decorations);
    }
    Ok(())
}

fn points_after_refresh(
    ed: &Editor,
    list: BufferId,
    groups: &FxHashMap<BufferId, FileGroup>,
) -> Vec<(ViewId, u32)> {
    let Some(buffer) = ed.buffers.get(list) else {
        return Vec::new();
    };
    let Some(previous) = buffer.ext.get::<ListSource>() else {
        return Vec::new();
    };
    let text = buffer.text();
    ed.views
        .iter()
        .filter(|(_, v)| v.buffer == list)
        .map(|(view, v)| {
            let row = text.line_of(v.sels.primary().head.min(text.len()));
            let next = previous
                .rendered
                .iter()
                .find(|(_, file)| file.lines.contains(&row))
                .and_then(|(id, old)| {
                    let new = groups.get(id)?;
                    let offset = row - old.lines.start;
                    if Arc::ptr_eq(&old.diagnostics, &new.diagnostics) {
                        return Some(new.lines.start + offset);
                    }
                    let found = offset.checked_sub(1).and_then(|index| {
                        let mut d = old.diagnostics[old.order[index as usize]].clone();
                        if old.version != new.version {
                            let changes = ed.buffers.get(*id)?.changes().since(old.version)?;
                            ned_core::diagnostics::store::map_set(std::slice::from_mut(&mut d), &changes);
                        }
                        let find = |exact: bool| {
                            new.order.iter().position(|i| {
                                let candidate = &new.diagnostics[*i];
                                (!exact || candidate.severity == d.severity)
                                    && candidate.range == d.range
                                    && candidate.source == d.source
                                    && candidate.code == d.code
                                    && candidate.message == d.message
                            })
                        };
                        find(true).or_else(|| find(false)).map(|index| index as u32 + 1)
                    });
                    Some((new.lines.start + found.unwrap_or(offset)).min(new.lines.end - 1))
                });
            (view, next.unwrap_or(row))
        })
        .collect()
}

pub(crate) fn keep_rows(ed: &mut Editor, list: BufferId, rows: Vec<(ViewId, u32)>) {
    let Some(text) = ed.buffers.get(list).map(|b| b.text()) else {
        return;
    };
    let last = text.line_of(text.len().saturating_sub(1));
    for (id, row) in rows {
        if let Some(view) = ed.views.get_mut(id) {
            let primary = view.sels.primary_index();
            view.sels
                .set(primary, Selection::at(text.line_range(row.min(last)).start));
        }
    }
}

pub(crate) async fn show(core: &AsyncCx, inv: &ned_core::Invocation) -> CmdResult {
    let source = inv.buffer;
    let dir = core
        .read(|r| inv.directory(r.editor()))?
        .ok_or_else(|| CmdError::user("The source buffer was killed"))?;
    let root = find_root(core, &dir).await?;
    let scope = ListScope {
        source,
        project: root.is_some(),
        dir: root.map_or(dir, |r| r.dir),
    };
    core.update(|cx| {
        let list = list_buffer(cx, scope)?;
        render(cx, list, Refresh::Rerun)?;
        let view = display_buffer(cx, list, DisplayAction::BottomPopup, DisplayParams::POPUP)
            .ok_or_else(|| CmdError::user("No window to show the diagnostics in"))?;
        let ed = cx.editor();
        ed.flush(list);
        let first = ed.buffers.get(list).map_or(0, |b| {
            let first = b.items.first(|_, item| {
                matches!(item.target, Some(Target::Location { file: FileRef::Buffer(id), .. }) if id == source)
            }).or_else(|| b.items.first(|_, _| true));
            first.and_then(|key| b.items.range(key)).map_or(0, |r| r.start)
        });
        if let Some(v) = ed.views.get_mut(view) {
            v.sels = SelectionSet::new(first);
        }
        Ok(())
    })?
}

/// Edits can move diagnostics without a new publication, so the idle timer calls this too.
pub(crate) fn follow(cx: &mut Cx<'_>) {
    if let Some(list) = cx.editor().singleton(KIND)
        && let Err(err) = render(cx, list, Refresh::Watch)
    {
        cx.editor().report_error("diagnostics list", &err);
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    ned_core::session::restore::register_singleton(reg, KIND);
    let parent = ned_core::mode::named(reg.editor(), "list").ok_or_else(|| RegisterError::Unknown {
        what: "mode",
        name: Arc::from("list"),
    })?;
    let style = ListStyle::register(reg);
    reg.extension(style);
    // Visual-line mode also enables wrapping in a narrow side window.
    let mut options = Vec::new();
    if let Some(word_wrap) = reg.editor().reg.options.id(WORD_WRAP.name) {
        options.push((word_wrap, Value::Bool(true)));
    }
    reg.mode(ModeDef {
        id: ModeId(0),
        name: Arc::from(MODE),
        kind: ModeKind::Major,
        parent: Some(parent),
        extra_parents: Default::default(),
        lighter: Some(Arc::from("Diagnostics")),
        keymap: KeymapId(0),
        options,
        detect: Default::default(),
        language: None,
        initial_state: None,
        setup: None,
        teardown: None,
        globalize: None,
        owner: reg.unit(),
        doc: Arc::from("Diagnostics grouped by file."),
    })?;
    Ok(())
}
