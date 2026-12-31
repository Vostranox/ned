// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The three-pane merge view for a conflicted file.
//! Track the conflicts present at opening. Locate each one in a pane by diffing
//! the file resolved in that pane's favor against the pane.
//! The panes show Git stages 2 and 3 (ours and theirs) against stage 1 (base).

use std::ops::Range;
use std::rc::Rc;

use futures_util::future::LocalBoxFuture;
use ned_base::{AnchorId, BufferId, CancelToken, FrameId, Prio, ViewId};
use ned_core::command::args::cancellable;
use ned_core::command::{ArgValue, Args, CmdResult, CommandEnd, Invocation, PostInvocationHook, StaticPlace};
use ned_core::compare::base::{self, Base, Stage};
use ned_core::compare::model::{self, Hunk, line_bytes};
use ned_core::compare::undo;
use ned_core::editor::Editor;
use ned_core::event::EventKind;
use ned_core::files::encoding::{FileForm, convert_line_breaks};
use ned_core::keymap::layer::{self, LayerDef, LayerWhen};
use ned_core::keymap::map::{self, Predicate};
use ned_core::keymap::resolve::KeyCtx;
use ned_core::modal::state::StateKind;
use ned_core::redisplay::HeaderLine;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::task::TaskScope;
use ned_core::value::{Handle, Value};
use ned_core::view::config::{self, WindowConfig};
use ned_core::view::ops;
use ned_core::view::window::Axis;
use ned_core::{AsyncCx, CmdError, CommandDef, Cx, Handler};
use ned_layout::Top;
use ned_text::{AnchorTree, DecorKind, Decoration, Eol, Gravity, StyledText, Text};

use super::parse::find_with_size;
use super::{Conflict, Conflicts, Faces, Keep, decoration, resolved};

pub const MAP: &str = "merge-view-in-normal";
pub const PANE_MAP: &str = "merge-view-versions-in-normal";
const NAMESPACE: &str = "conflict-merge";
const COMMAND: &str = "conflict.merge_view";

/// Leave this many rows above and below the conflict's first line when possible.
const CONTEXT: u32 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Version {
    Ours,
    Theirs,
}

impl Version {
    const BOTH: [Version; 2] = [Version::Ours, Version::Theirs];

    fn index(self) -> usize {
        match self {
            Version::Ours => 0,
            Version::Theirs => 1,
        }
    }

    fn other(self) -> Version {
        match self {
            Version::Ours => Version::Theirs,
            Version::Theirs => Version::Ours,
        }
    }

    fn stage(self) -> Stage {
        match self {
            Version::Ours => Stage::Ours,
            Version::Theirs => Stage::Theirs,
        }
    }

    fn keep(self) -> Keep {
        match self {
            Version::Ours => Keep::Ours,
            Version::Theirs => Keep::Theirs,
        }
    }

    fn label(self) -> &'static str {
        self.keep().label()
    }
}

#[derive(Debug)]
struct Region {
    /// Its lines in the two panes, ours first.
    lines: [Range<u32>; 2],
    /// Where it starts in the file, staying before text inserted there.
    start: AnchorId,
    /// Anchors bracket insertions until [`settle`] chooses the end after each command.
    end: [AnchorId; 2],
    open: bool,
}

#[derive(Debug)]
struct View {
    result: BufferId,
    window: ViewId,
    /// The buffers and windows of the two panes, ours first.
    panes: [(BufferId, ViewId); 2],
    regions: Vec<Region>,
    changed: [Vec<Hunk>; 2],
    following: bool,
    saved: Option<(FrameId, WindowConfig)>,
}

impl View {
    /// `Some(None)` is the result, `Some(Some(version))` a pane, and `None` outside the view.
    fn place(&self, view: ViewId) -> Option<Option<Version>> {
        if view == self.window {
            return Some(None);
        }
        Version::BOTH
            .into_iter()
            .find(|v| self.panes[v.index()].1 == view)
            .map(Some)
    }

    fn holds(&self, b: BufferId) -> bool {
        b == self.result || self.panes.iter().any(|(pane, _)| *pane == b)
    }
}

#[derive(Debug, Default)]
struct Views(Vec<View>);

fn of_window(ed: &Editor, view: ViewId) -> Option<(&View, Option<Version>)> {
    ed.ext
        .get::<Views>()?
        .0
        .iter()
        .find_map(|m| m.place(view).map(|place| (m, place)))
}

fn of_buffer(ed: &Editor, b: BufferId) -> Option<usize> {
    ed.ext.get::<Views>()?.0.iter().position(|m| m.holds(b))
}

fn of_result(ed: &Editor, b: BufferId) -> Option<&View> {
    ed.ext.get::<Views>()?.0.iter().find(|m| m.result == b)
}

fn of_result_mut(ed: &mut Editor, b: BufferId) -> Option<&mut View> {
    ed.ext.get_mut::<Views>()?.0.iter_mut().find(|m| m.result == b)
}

pub(super) fn result_window(ed: &Editor, b: BufferId) -> Option<ViewId> {
    of_result(ed, b).map(|m| m.window)
}

pub(super) fn pane(ed: &Editor, b: BufferId) -> Option<BufferId> {
    of_result(ed, b).map(|m| m.panes[0].0)
}

fn commands_state(ctx: &KeyCtx<'_>) -> bool {
    let ed = ctx.editor();
    ctx.state()
        .and_then(|s| ed.reg.states.get(s))
        .is_some_and(|s| s.kind == StateKind::Command)
}

fn in_view(ctx: &KeyCtx<'_>) -> bool {
    ctx.view()
        .is_some_and(|view| of_window(ctx.editor(), view).is_some())
        && commands_state(ctx)
}

fn in_pane(ctx: &KeyCtx<'_>) -> bool {
    ctx.view()
        .is_some_and(|view| matches!(of_window(ctx.editor(), view), Some((_, Some(_)))))
        && commands_state(ctx)
}

macro_rules! in_panes {
    ($rest:literal) => {
        concat!(
            "In a pane of a conflict's merge view (`\\<menu:conflict>\\[conflict.merge_view]` in the conflict menu): ",
            $rest
        )
    };
}

type KeyWhen = fn(&KeyCtx<'_>) -> bool;

const IN_WINDOWS: [(&str, StaticPlace, &str, crate::SyncHandler); 3] = [
    (
        "conflict.merge_take",
        StaticPlace::States(&["merge-view-versions-in-normal"]),
        in_panes!(
            "take this pane's version of the conflict at point into the file below.\n\
             `\\<merge-view-versions-in-normal>\\[conflict.merge_take]` replaces the conflict, including its markers. \
             If the file already holds just the other pane's version, it appends this one to keep both."
        ),
        |cx, inv, _| take(cx, inv.view),
    ),
    (
        "conflict.merge_next",
        StaticPlace::States(&["merge-view-in-normal"]),
        "In a conflict's merge view (`conflict.merge_view`): move all three windows to the next open conflict.\n\
         `\\<merge-view-in-normal>\\[conflict.merge_next]` works in any window and skips conflicts resolved by hand too.",
        |cx, inv, _| motion(cx, inv.view, true),
    ),
    (
        "conflict.merge_previous",
        StaticPlace::States(&["merge-view-in-normal"]),
        "In a conflict's merge view (`conflict.merge_view`): move all three windows to the previous open conflict.\n\
         `\\<merge-view-in-normal>\\[conflict.merge_previous]` works in any window and skips conflicts resolved by hand too.",
        |cx, inv, _| motion(cx, inv.view, false),
    ),
];

pub(super) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let maps: [(&str, &str, KeyWhen); 2] = [
        (
            MAP,
            "The keys of a conflict's merge view, in its three windows.",
            in_view,
        ),
        (
            PANE_MAP,
            "The keys of a conflict's merge view's panes, ours's and theirs's.",
            in_pane,
        ),
    ];
    for (name, doc, when) in maps {
        let keymap = map::define(reg, name, Some(std::sync::Arc::from(doc)), None)?;
        layer::register(
            reg,
            LayerDef {
                name: std::sync::Arc::from(name),
                // Over `merge-conflicts-in-normal`, whose motions visit conflicts in the file alone.
                priority: layer::priority::STATE + 2,
                keymap,
                when: LayerWhen::When(Predicate::Key(when)),
                owner: Default::default(),
                registered: 0,
            },
        )?;
    }
    ned_core::decor::namespace(reg.editor(), NAMESPACE);
    reg.command(CommandDef::at(
        StaticPlace::States(&["merge-conflicts-in-normal", "merge-view-versions-in-normal"]),
        COMMAND,
        "In an unmerged Git file with conflict markers (`conflict.menu`) or in a merge view pane: \
         open or close the merge view, with ours and theirs above the file.\n\
         Use `\\<menu:conflict>\\[conflict.merge_view]` in the conflict menu, `\\<merge-view-versions-in-normal>\\[conflict.merge_view]` in a pane, \
         or `git.compare_dwim` on the file in Git status. With a buffer argument, use that buffer's merge view.",
        Handler::Async(merge_view),
    ))?;
    for (name, place, doc, run) in IN_WINDOWS {
        reg.command(CommandDef::at(place, name, doc, Handler::Sync(run)))?;
    }
    reg.post_invocation(Rc::new(Settle));
    let hooks: [(EventKind, crate::EventHandler); 3] = [
        (EventKind::BufferKilled, on_killed),
        (EventKind::LayoutChanged, on_layout),
        (EventKind::CommandPost, on_layout),
    ];
    for (kind, hook) in hooks {
        reg.on(crate::global_subscription(reg.unit(), kind, false, hook));
    }
    Ok(())
}

fn on_killed(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if let Some(Value::Handle(Handle::Buffer(b))) = args.first()
        && let Some(i) = of_buffer(cx.editor(), *b)
    {
        close(cx, i, false);
        cx.editor()
            .message("A buffer of the merge view was killed: the merge view closed");
    }
    Ok(Value::Nil)
}

/// Restoring the saved layout here would undo the user's window changes.
fn on_layout(cx: &mut Cx<'_>, _args: &[Value]) -> Result<Value, CmdError> {
    let ed = cx.editor();
    let Some(views) = ed.ext.get::<Views>() else {
        return Ok(Value::Nil);
    };
    let shows = |view: ViewId, b: BufferId| ed.views.get(view).is_some_and(|v| v.buffer == b);
    let gone = views
        .0
        .iter()
        .position(|m| !shows(m.window, m.result) || m.panes.iter().any(|(b, view)| !shows(*view, *b)));
    if let Some(i) = gone {
        close(cx, i, false);
        cx.editor()
            .message("A window of the merge view went: the merge view closed");
    }
    Ok(Value::Nil)
}

fn merge_view(core: AsyncCx, inv: Invocation, args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let given = match args.0.first() {
            Some(ArgValue::Buffer(b) | ArgValue::Value(Value::Handle(Handle::Buffer(b)))) => Some(*b),
            _ => None,
        };
        let b = given.unwrap_or(inv.buffer);
        let closed = core.update(|cx| {
            let open = cx.editor().ext.get::<Views>().and_then(|views| {
                views
                    .0
                    .iter()
                    .position(|m| m.place(inv.view).is_some() || m.holds(b))
            });
            open.map(|i| close(cx, i, true)).is_some()
        })?;
        if closed {
            return Ok(());
        }
        open(&core, &inv, b).await
    })
}

struct Read {
    file: std::path::PathBuf,
    lookup: super::MarkerWidth,
    form: FileForm,
    version: ned_base::Version,
    texts: [base::Decoded; 2],
    found: Found,
}

struct Found {
    conflicts: Vec<(Conflict, [Range<u32>; 2])>,
    labels: [String; 2],
    changed: [Vec<Hunk>; 2],
}

async fn open(core: &AsyncCx, inv: &Invocation, b: BufferId) -> CmdResult {
    let read = core.update(|cx| {
        let ed = cx.editor();
        ed.flush(b);
        let buffer = ed.buffers.get_mut(b)?;
        let Some(file) = buffer.file.as_ref().map(|f| f.path.clone()) else {
            return Some(Err(buffer.name().to_string()));
        };
        let lookup = super::marker_width(core, buffer);
        Some(Ok((
            file,
            buffer.form(),
            buffer.text().clone(),
            buffer.version(),
            lookup,
        )))
    })?;
    let (file, form, text, version, lookup) = match read {
        Some(Ok(read)) => read,
        Some(Err(name)) => {
            return Err(CmdError::user(format!(
                "{name} visits no file: the merge view reads git's versions of one"
            )));
        }
        None => return Err(CmdError::user("The buffer is gone")),
    };
    let cancel = inv.cancel.clone();
    let (width, unmerged) = futures_util::join!(
        cancellable(&cancel, lookup.clone()),
        base::unmerged(core, &file, &cancel)
    );
    let width = width?;
    if unmerged != Some(true) {
        let name = file.file_name().map(|n| n.to_string_lossy().into_owned());
        return Err(CmdError::user(format!(
            "Git lists no conflict in {}: keep a version with the conflict menu",
            name.unwrap_or_default()
        )));
    }
    let mut stages = Vec::with_capacity(3);
    for stage in [Stage::Ours, Stage::Theirs, Stage::Base] {
        stages.push(base::read_git(core, &file, &Base::Stage(stage), form, &cancel).await?);
    }
    let [ours, theirs, merge_base]: [base::Decoded; 3] = stages
        .try_into()
        .map_err(|_| CmdError::user("Git gave no versions"))?;
    let texts = [ours.clone(), theirs.clone()];
    let found = core
        .services()
        .cpu
        .run(Prio::Interactive, cancel.clone(), move |cancel| {
            found(&text, [&ours.text, &theirs.text], &merge_base.text, width, cancel)
        })
        .await
        .map_err(|_| CmdError::Cancelled)?
        .map_err(|_| CmdError::Cancelled)?;
    if found.conflicts.is_empty() {
        return Err(CmdError::user("No conflicts in this buffer"));
    }
    let read = Read {
        file,
        lookup,
        form,
        version,
        texts,
        found,
    };
    core.update(|cx| {
        crate::stale::check_view(cx.editor(), inv)?;
        show(cx, inv.view, b, read)
    })?
}

/// Conflict markers split on LF. A lone CR belongs to the line.
fn with_endings(mut text: Text, eol: Eol) -> Text {
    let change = convert_line_breaks(&text, Eol::Lf, eol);
    if !change.is_empty() {
        change.apply(&mut text);
    }
    text
}

fn marker_size(buffer: &ned_core::buffer::Buffer) -> Option<usize> {
    buffer.ext.get::<Conflicts>()?.width.as_ref()?.peek().copied()
}

fn found(
    text: &Text,
    panes: [&Text; 2],
    merge_base: &Text,
    width: usize,
    cancel: &CancelToken,
) -> Result<Found, ned_base::Cancelled> {
    // A checkout may add a CR to every line. Only the line numbers pass back to the original texts.
    let text = with_endings(text.clone(), Eol::Lf);
    let source = text.slice(0..text.len()).to_cow();
    let list = find_with_size(&source, width).conflicts;
    let mut lines: [Vec<Range<u32>>; 2] = Default::default();
    let mut changed: [Vec<Hunk>; 2] = Default::default();
    for v in Version::BOTH {
        let pane = panes[v.index()];
        let (resolved, kept) = resolved(&source, &list, v.keep());
        let aligned = with_endings(pane.clone(), Eol::Lf);
        let hunks = model::hunks(&Text::from(resolved.as_str()), &aligned, cancel)?;
        lines[v.index()] = kept.iter().map(|range| map_lines(&hunks, range)).collect();
        changed[v.index()] = model::hunks(merge_base, pane, cancel)?;
    }
    let changed = still_to_decide(changed, panes, &lines);
    let [ours, theirs] = lines;
    let labels = Version::BOTH.map(|v| label(&source, list.first(), v));
    let conflicts = list
        .into_iter()
        .zip(ours.into_iter().zip(theirs))
        .map(|(c, (o, t))| (c, [o, t]))
        .collect();
    Ok(Found {
        conflicts,
        changed,
        labels,
    })
}

/// Keep clean changes tinted. Different edits on the same or adjacent base lines
/// conflict, but those outside the remaining conflict ranges were already resolved.
fn still_to_decide(
    changed: [Vec<Hunk>; 2],
    panes: [&Text; 2],
    lines: &[Vec<Range<u32>>; 2],
) -> [Vec<Hunk>; 2] {
    let lines_of = |v: Version, h: &Hunk| {
        let text = panes[v.index()];
        text.slice(line_bytes(text, &h.b)).to_cow().into_owned()
    };
    Version::BOTH.map(|v| {
        let others = &changed[v.other().index()];
        changed[v.index()]
            .iter()
            .filter(|h| {
                // Hunks are sorted by base line. Adjacent hunks can conflict too.
                let first = others.partition_point(|o| o.a.end < h.a.start);
                let conflicting = others[first..]
                    .iter()
                    .take_while(|o| o.a.start <= h.a.end)
                    .any(|o| h.a != o.a || lines_of(v, h) != lines_of(v.other(), o));
                let held = lines[v.index()]
                    .iter()
                    .any(|l| l.start <= h.b.end && h.b.start <= l.end);
                !conflicting || held
            })
            .cloned()
            .collect()
    })
}

fn label(text: &str, c: Option<&Conflict>, v: Version) -> String {
    let name = v.label().to_lowercase();
    let marker = c.map(|c| match v {
        Version::Ours => c.lines.start,
        Version::Theirs => c.lines.end.saturating_sub(1),
    });
    let own = marker
        .and_then(|line| text.lines().nth(line as usize))
        .and_then(|line| line.split_once(' ').map(|(_, name)| name))
        .map(str::trim)
        .unwrap_or_default();
    if own.is_empty() {
        name
    } else {
        format!("{name} ({own})")
    }
}

/// A bound inside a hunk includes the whole hunk. Insertions at a bound stay outside.
fn map_lines(hunks: &[Hunk], lines: &Range<u32>) -> Range<u32> {
    let start = map_bound(hunks, lines.start, true);
    start..map_bound(hunks, lines.end, false).max(start)
}

fn map_bound(hunks: &[Hunk], at: u32, start: bool) -> u32 {
    let mut moved = 0i64;
    for h in hunks {
        if h.a.start < at && at < h.a.end {
            return if start { h.b.start } else { h.b.end };
        }
        let before = h.a.end < at || (h.a.end == at && (h.a.start < at || start));
        if !before {
            break;
        }
        moved += i64::from(h.b.end - h.b.start) - i64::from(h.a.end - h.a.start);
    }
    u32::try_from(i64::from(at) + moved).unwrap_or(0)
}

fn show(cx: &mut Cx<'_>, from: ViewId, b: BufferId, read: Read) -> CmdResult {
    let ed = cx.editor();
    ed.flush(b);
    if !ed.buffers.get(b).is_some_and(|buffer| {
        buffer.version() == read.version
            && super::current_width(buffer, &read.lookup)
            && buffer.form() == read.form
            && buffer.file.as_ref().is_some_and(|f| f.path == read.file)
    }) {
        return Err(CmdError::user("The file changed meanwhile; try again"));
    }
    let at = ops::locate(ed, from).ok_or(CmdError::Cancelled)?;
    let tab = ed
        .frames
        .get(at.frame)
        .and_then(|f| f.tabs.get(at.tab))
        .ok_or(CmdError::Cancelled)?;
    let saved = Some((at.frame, WindowConfig::of_tab(ed, tab)));
    let mut panes = Vec::with_capacity(2);
    for v in Version::BOTH {
        let made = base::git_buffer(
            cx,
            &read.file,
            &Base::Stage(v.stage()),
            read.texts[v.index()].clone(),
        );
        match made {
            Ok(pane) => panes.push(pane),
            Err(err) => {
                for pane in panes {
                    cx.editor().kill_buffer(pane);
                }
                return Err(err);
            }
        }
    }
    let panes = [panes[0], panes[1]];
    let windows = match lay_out(cx, from, b, panes) {
        Ok(windows) => windows,
        Err(err) => {
            let ed = cx.editor();
            if let Some((frame, config)) = &saved {
                config::restore(ed, *frame, at.tab, config);
            }
            for pane in panes {
                ed.kill_buffer(pane);
            }
            return Err(err);
        }
    };
    let ed = cx.editor();
    let label_face = ed.ext.get::<Faces>().map(|f| f.label);
    for v in Version::BOTH {
        if let Some(buffer) = ed.buffers.get_mut(panes[v.index()]) {
            buffer.ext.insert(HeaderLine {
                left: StyledText::plain(&format!(" {}", read.found.labels[v.index()]), label_face),
                ..HeaderLine::default()
            });
        }
        undo::keep_journal(ed, windows[v.index()], from);
    }
    ed.flush(b);
    let regions = ed.buffers.get_mut(b).map_or_else(Vec::new, |buffer| {
        let spans: Vec<Range<usize>> = read
            .found
            .conflicts
            .iter()
            .map(|(c, _)| line_bytes(buffer.text(), &c.lines))
            .collect();
        let anchors = buffer.derived().anchors;
        read.found
            .conflicts
            .iter()
            .zip(spans)
            .map(|((_, lines), span)| Region {
                lines: lines.clone(),
                start: anchors.create(span.start, Gravity::Left),
                end: [Gravity::Left, Gravity::Right].map(|g| anchors.create(span.end, g)),
                open: true,
            })
            .collect()
    });
    let view = View {
        result: b,
        window: from,
        panes: [(panes[0], windows[0]), (panes[1], windows[1])],
        regions,
        changed: read.found.changed,
        following: false,
        saved,
    };
    let line = point_line(ed, from).unwrap_or(0);
    let spans = spans(ed, &view);
    let first = spans.iter().position(|span| span.end > line).unwrap_or(0);
    ed.ext.get_or_default::<Views>().0.push(view);
    paint(ed, b);
    let _ = ops::select(ed, from);
    go_to(ed, b, first);
    Ok(())
}

fn lay_out(
    cx: &mut Cx<'_>,
    from: ViewId,
    b: BufferId,
    panes: [BufferId; 2],
) -> Result<[ViewId; 2], CmdError> {
    let small = |_| CmdError::user("The frame is too small for the merge view");
    let ed = cx.editor();
    ops::show(ed, from, b).map_err(small)?;
    ops::delete_others(ed, from).map_err(small)?;
    let ours = ops::split_showing(cx, from, Axis::Vertical, false, None, panes[0]).map_err(small)?;
    let theirs = ops::split_showing(cx, ours, Axis::Horizontal, true, None, panes[1]).map_err(small)?;
    Ok([ours, theirs])
}

fn paint(ed: &mut Editor, b: BufferId) {
    let Some(faces) = ed.ext.get::<Faces>().copied() else {
        return;
    };
    let ns = ned_core::decor::namespace(ed, NAMESPACE);
    let Some(m) = of_result(ed, b) else {
        return;
    };
    let painted: Vec<(BufferId, Vec<Decoration>)> = Version::BOTH
        .into_iter()
        .filter_map(|v| {
            let pane = m.panes[v.index()].0;
            let resolved: Vec<Range<u32>> = m
                .regions
                .iter()
                .filter(|r| !r.open)
                .map(|r| r.lines[v.index()].clone())
                .collect();
            let face = match v {
                Version::Ours => faces.ours,
                Version::Theirs => faces.theirs,
            };
            let text = ed.buffers.get(pane)?.text();
            Some((pane, tints(text, &m.changed[v.index()], &resolved, face)))
        })
        .collect();
    for (pane, tints) in painted {
        if let Some(buffer) = ed.buffers.get_mut(pane) {
            buffer.derived().decor.replace(ns, None, tints);
        }
    }
}

fn tints(text: &Text, hunks: &[Hunk], resolved: &[Range<u32>], face: ned_base::FaceId) -> Vec<Decoration> {
    let mut lines = Vec::new();
    for h in hunks {
        let mut cuts: Vec<&Range<u32>> = resolved
            .iter()
            .filter(|r| !r.is_empty() && r.start < h.b.end && h.b.start < r.end)
            .collect();
        cuts.sort_by_key(|r| r.start);
        let mut from = h.b.start;
        for cut in cuts {
            if from < cut.start {
                lines.push(from..cut.start);
            }
            from = from.max(cut.end);
        }
        if from < h.b.end {
            lines.push(from..h.b.end);
        }
    }
    lines
        .into_iter()
        .map(|lines| decoration(line_bytes(text, &lines), DecorKind::LineFace { face }))
        .collect()
}

fn close(cx: &mut Cx<'_>, i: usize, restore: bool) {
    let ed = cx.editor();
    let Some(views) = ed.ext.get_mut::<Views>() else {
        return;
    };
    if i >= views.0.len() {
        return;
    }
    let view = views.0.remove(i);
    for (_, window) in view.panes {
        undo::drop_journal(ed, window);
    }
    ed.flush(view.result);
    if let Some(buffer) = ed.buffers.get_mut(view.result) {
        let anchors = buffer.derived().anchors;
        for r in &view.regions {
            for a in [r.start, r.end[0], r.end[1]] {
                anchors.release(a);
            }
        }
    }
    let restored = restore
        && view.saved.as_ref().is_some_and(|(frame, config)| {
            ops::locate(ed, view.window)
                .is_some_and(|at| at.frame == *frame && config::restore(ed, *frame, at.tab, config))
        });
    for (pane, window) in view.panes {
        if !restored && ed.views.get(window).is_some_and(|v| v.buffer == pane) {
            let _ = ops::delete(ed, window);
        }
        if ed.buffers.get(pane).is_some() {
            ed.kill_buffer(pane);
        }
    }
}

pub(super) fn resolved_all(cx: &mut Cx<'_>, b: BufferId) {
    let ed = cx.editor();
    let open = ed
        .ext
        .get::<Views>()
        .and_then(|views| views.0.iter().position(|m| m.result == b));
    if let Some(i) = open {
        close(cx, i, true);
    }
}

fn point_line(ed: &Editor, view: ViewId) -> Option<u32> {
    let v = ed.views.get(view)?;
    Some(ed.buffers.get(v.buffer)?.text().line_of(v.sels.primary().head))
}

fn spans(ed: &Editor, view: &View) -> Vec<Range<u32>> {
    let Some(buffer) = ed.buffers.get(view.result) else {
        return Vec::new();
    };
    let text = buffer.text();
    let line = |at: usize| {
        if at >= text.len() {
            text.line_count()
        } else {
            text.line_of(at)
        }
    };
    byte_spans(ed, view)
        .into_iter()
        .map(|span| line(span.start)..line(span.end).max(line(span.start)))
        .collect()
}

fn byte_spans(ed: &Editor, view: &View) -> Vec<Range<usize>> {
    let Some(buffer) = ed.buffers.get(view.result) else {
        return Vec::new();
    };
    view.regions
        .iter()
        .map(|r| {
            let (start, ends) = bounds(buffer.anchors(), r);
            start..end_of(buffer.text(), start, ends)
        })
        .collect()
}

fn bounds(anchors: &AnchorTree, r: &Region) -> (usize, [usize; 2]) {
    let start = anchors.pos(r.start).unwrap_or(0);
    (start, r.end.map(|a| anchors.pos(a).unwrap_or(start).max(start)))
}

/// Where a conflict starting at `start` ends in `text`. Two anchors bracket text inserted at the end.
/// Replacing the whole conflict (a pane or menu choice, or an undo) pushes `before` back to `start`.
/// If `after` then falls at a line start or EOF, the replacement belongs to the conflict. Otherwise
/// `before` marks the end so typing, opening or pasting a line after the conflict stays outside it.
fn end_of(text: &Text, start: usize, [before, after]: [usize; 2]) -> usize {
    let line_start = after >= text.len() || text.line_range(text.line_of(after)).start == after;
    if before == start && line_start {
        after
    } else {
        before
    }
}

/// Settle after each command so the next edit is judged alone.
struct Settle;

impl PostInvocationHook for Settle {
    fn after(&self, cx: &mut Cx<'_>, _ended: &CommandEnd<'_>) {
        let ed = cx.editor();
        let Some(results) = ed
            .ext
            .get::<Views>()
            .map(|views| views.0.iter().map(|m| m.result).collect::<Vec<_>>())
        else {
            return;
        };
        for b in results {
            settle(ed, b);
        }
    }
}

fn settle(ed: &mut Editor, b: BufferId) {
    ed.flush(b);
    let Some(m) = of_result(ed, b) else {
        return;
    };
    let Some(buffer) = ed.buffers.get(b) else {
        return;
    };
    let (text, anchors) = (buffer.text(), buffer.anchors());
    let ends: Vec<([AnchorId; 2], [usize; 2])> = m
        .regions
        .iter()
        .map(|r| {
            let (start, ends) = bounds(anchors, r);
            (r.end, settled(text, start, ends))
        })
        .collect();
    if let Some(buffer) = ed.buffers.get_mut(b) {
        let anchors = buffer.derived().anchors;
        for (pair, at) in ends {
            for (a, at) in pair.into_iter().zip(at) {
                if anchors.pos(a) != Some(at) {
                    anchors.set(a, at);
                }
            }
        }
    }
}

/// In an empty conflict, keep the second anchor after the text being typed
/// so a line typed one character at a time counts like a pasted line.
fn settled(text: &Text, start: usize, ends: [usize; 2]) -> [usize; 2] {
    let end = end_of(text, start, ends);
    if end == start { [end, ends[1]] } else { [end, end] }
}

/// Wait for idle so edits in the same burst share one update to the panes.
pub(super) fn follow(cx: &mut Cx<'_>, b: BufferId) {
    let Some(m) = of_result_mut(cx.editor(), b) else {
        return;
    };
    if std::mem::replace(&mut m.following, true) {
        return;
    }
    cx.spawn(TaskScope::Detached, "merge view", move |core| {
        Box::pin(async move {
            core.idle().await;
            let _ = core.update(|cx| {
                let ed = cx.editor();
                if let Some(m) = of_result_mut(ed, b) {
                    m.following = false;
                }
                follow_now(ed, b, false);
            });
        })
    });
}

fn follow_now(ed: &mut Editor, b: BufferId, now: bool) {
    ed.flush(b);
    let Some(m) = of_result(ed, b) else {
        return;
    };
    let Some(conflicts) = file_conflicts(ed, b, now) else {
        return;
    };
    let holds = held(&spans(ed, m), &conflicts);
    let changed = m.regions.iter().zip(&holds).any(|(r, c)| r.open != c.is_some());
    let moves: Vec<(AnchorId, [AnchorId; 2], Range<u32>)> = m
        .regions
        .iter()
        .zip(&holds)
        .filter_map(|(r, c)| c.map(|c| (r.start, r.end, conflicts[c].clone())))
        .collect();
    if let Some(buffer) = ed.buffers.get_mut(b) {
        let bytes: Vec<Range<usize>> = moves
            .iter()
            .map(|(_, _, lines)| line_bytes(buffer.text(), lines))
            .collect();
        let anchors = buffer.derived().anchors;
        for ((start, [before, after], _), bytes) in moves.into_iter().zip(bytes) {
            for (a, at) in [(start, bytes.start), (before, bytes.end), (after, bytes.end)] {
                if anchors.pos(a) != Some(at) {
                    anchors.set(a, at);
                }
            }
        }
    }
    if let Some(m) = of_result_mut(ed, b) {
        for (r, c) in m.regions.iter_mut().zip(&holds) {
            r.open = c.is_some();
        }
    }
    if changed {
        paint(ed, b);
    }
}

/// Motions and `merge_take` need current markers. Idle updates can wait for the scan.
fn file_conflicts(ed: &Editor, b: BufferId, now: bool) -> Option<Vec<Range<u32>>> {
    let buffer = ed.buffers.get(b)?;
    let found = buffer
        .ext
        .get::<Conflicts>()
        .filter(|state| state.followed && state.version == buffer.version());
    if let Some(state) = found {
        return Some(state.list.iter().map(|c| c.lines.clone()).collect());
    }
    if !now {
        return None;
    }
    let text = buffer.text();
    Some(
        find_with_size(&text.slice(0..text.len()).to_cow(), marker_size(buffer)?)
            .conflicts
            .into_iter()
            .map(|c| c.lines)
            .collect(),
    )
}

/// Match overlaps in order. Undoing a paste across two conflicts can leave both spans
/// covering both conflicts. Pair equal-sized gaps in order too, since a revert can
/// restore markers beside an empty span.
fn held(spans: &[Range<u32>], conflicts: &[Range<u32>]) -> Vec<Option<usize>> {
    let mut out = vec![None; spans.len()];
    let mut matched = Vec::new();
    let mut next = 0;
    for (c, lines) in conflicts.iter().enumerate() {
        let meets = |span: &Range<u32>| !span.is_empty() && span.start < lines.end && lines.start < span.end;
        if let Some(i) = spans.iter().skip(next).position(meets) {
            out[next + i] = Some(c);
            matched.push((c, next + i));
            next += i + 1;
        }
    }
    let (mut c, mut i) = (0, 0);
    for (to_c, to_i) in matched.into_iter().chain([(conflicts.len(), spans.len())]) {
        if to_c - c == to_i - i {
            for k in 0..to_c - c {
                out[i + k] = Some(c + k);
            }
        }
        (c, i) = (to_c + 1, to_i + 1);
    }
    out
}

fn here(ed: &Editor, view: ViewId) -> Result<(&View, Option<Version>), CmdError> {
    of_window(ed, view).ok_or_else(|| CmdError::user("This window is no merge view's"))
}

fn motion(cx: &mut Cx<'_>, view: ViewId, forward: bool) -> CmdResult {
    let ed = cx.editor();
    let result = here(ed, view)?.0.result;
    follow_now(ed, result, true);
    let (m, place) = here(ed, view)?;
    let starts: Vec<u32> = match place {
        None => spans(ed, m).into_iter().map(|span| span.start).collect(),
        Some(v) => m.regions.iter().map(|r| r.lines[v.index()].start).collect(),
    };
    let open: Vec<(usize, u32)> = starts
        .into_iter()
        .enumerate()
        .filter(|(i, _)| m.regions[*i].open)
        .collect();
    if open.is_empty() {
        return Err(CmdError::user("No more conflicts"));
    }
    let line = point_line(ed, view).unwrap_or(0);
    let found = if forward {
        open.iter().find(|(_, start)| *start > line)
    } else {
        open.iter().rev().find(|(_, start)| *start < line)
    };
    let (i, _) = *found.ok_or_else(|| {
        CmdError::user(if forward {
            "No later conflict"
        } else {
            "No earlier conflict"
        })
    })?;
    go_to(ed, result, i);
    Ok(())
}

fn go_to(ed: &mut Editor, b: BufferId, i: usize) {
    let Some(m) = of_result(ed, b) else {
        return;
    };
    let Some(region) = m.regions.get(i) else {
        return;
    };
    let span = spans(ed, m).get(i).cloned().unwrap_or_default();
    let mut places = vec![(m.window, span.start)];
    for v in Version::BOTH {
        places.push((m.panes[v.index()].1, region.lines[v.index()].start));
    }
    let nth = m.regions[..=i].iter().filter(|r| r.open).count();
    let count = m.regions.iter().filter(|r| r.open).count();
    for (window, line) in places {
        put_point(ed, window, line);
    }
    ed.message(format!("Conflict {nth} of {count}"));
}

fn put_point(ed: &mut Editor, view: ViewId, line: u32) {
    let Some(at) = ed
        .views
        .get(view)
        .and_then(|v| ed.buffers.get(v.buffer))
        .map(|b| {
            let text = b.text();
            if line >= text.line_count() {
                text.len()
            } else {
                text.line_range(line).start
            }
        })
    else {
        return;
    };
    if let Some(v) = ed.views.get_mut(view) {
        let primary = v.sels.primary_index();
        v.sels.set(
            primary,
            ned_text::Selection {
                head: at,
                mark: None,
                goal: None,
            },
        );
    }
    ned_core::view::view::with_layout(ed, view, |layout, doc| {
        let height = layout.rows();
        let shown = layout
            .rows_between(doc, layout.top(), Top::at(line), height)
            .is_some_and(|n| n >= i64::from(CONTEXT.min(line)) && n + i64::from(CONTEXT) < i64::from(height));
        if !shown {
            layout.set_top(Top::at(line.saturating_sub(CONTEXT)));
        }
    });
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Take {
    Conflict(Range<u32>),
    After,
    Whole,
}

/// The file text decides whether to append, even after a hand edit or undo.
fn plan(span: &str, mine: &str, other: &str, width: usize) -> Option<Take> {
    let found = find_with_size(span, width);
    if !found.stray.is_empty() {
        return None;
    }
    if let Some(c) = found.conflicts.first() {
        Some(Take::Conflict(c.lines.clone()))
    } else if span == other && other != mine {
        Some(Take::After)
    } else {
        Some(Take::Whole)
    }
}

fn take(cx: &mut Cx<'_>, view: ViewId) -> CmdResult {
    let ed = cx.editor();
    let result = here(ed, view)?.0.result;
    follow_now(ed, result, true);
    let (m, place) = here(ed, view)?;
    let v = place.ok_or_else(|| CmdError::user("`conflict.merge_take` works in ours's or theirs's pane"))?;
    let line = point_line(ed, view).unwrap_or(0);
    let i = m
        .regions
        .iter()
        .position(|r| {
            let lines = &r.lines[v.index()];
            lines.contains(&line) || (lines.is_empty() && lines.start == line)
        })
        .ok_or_else(|| CmdError::user("No conflict at point"))?;
    let buffer = ed
        .buffers
        .get(result)
        .ok_or_else(|| CmdError::user("The file's buffer is gone"))?;
    let text = buffer.text();
    let eol = buffer.form().text_eol();
    let version = |side: Version| {
        let pane = ed
            .buffers
            .get(m.panes[side.index()].0)
            .ok_or(CmdError::Cancelled)?;
        if side == v {
            base::check_source(pane)?;
        }
        let text = pane.text();
        let bytes = line_bytes(text, &m.regions[i].lines[side.index()]);
        let lines = Text::from_rope(text.rope().byte_slice(bytes).into());
        let lines = with_endings(lines, eol);
        Ok::<_, CmdError>(lines.slice(0..lines.len()).to_cow().into_owned())
    };
    let (mine, other) = (version(v)?, version(v.other())?);
    let span = byte_spans(ed, m)
        .get(i)
        .cloned()
        .ok_or_else(|| CmdError::user("No conflict at point"))?;
    let held = text.slice(span.clone()).to_cow().into_owned();
    let width = marker_size(buffer).ok_or(CmdError::Cancelled)?;
    let plan = plan(&held, &mine, &other, width).ok_or(CmdError::Cancelled)?;
    let after = plan == Take::After;
    // Replace the full span so undo and redo cover it too (see `end_of`).
    let put = match plan {
        Take::Conflict(lines) => {
            let first = text.line_of(span.start);
            let bytes = line_bytes(text, &(first + lines.start..first + lines.end));
            let mut put = held;
            put.replace_range(bytes.start - span.start..bytes.end - span.start, &mine);
            put
        }
        Take::After if !held.is_empty() && !held.ends_with('\n') => {
            format!("{held}{}{mine}", eol.line_break())
        }
        Take::After => held + &mine,
        Take::Whole => mine,
    };
    let ends = m.regions[i].end;
    let before = undo::node(cx, result).ok_or_else(|| CmdError::user("The file has no undo history"))?;
    cx.edit(result)
        .and_then(|mut tx| tx.replace(span.clone(), &put))
        .map_err(|err| CmdError::user(err.to_string()))?;
    let ed = cx.editor();
    ed.flush(result);
    if let Some(buffer) = ed.buffers.get_mut(result) {
        let anchors = buffer.derived().anchors;
        for a in ends {
            anchors.set(a, span.start + put.len());
        }
    }
    undo::window_copied(cx, view, result, before);
    super::schedule(cx, result);
    cx.editor().message(if after {
        format!(
            "{} after {} in the file",
            v.label(),
            v.other().label().to_lowercase()
        )
    } else {
        format!("{} in the file", v.label())
    });
    Ok(())
}

#[cfg(test)]
mod tests;
