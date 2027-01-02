// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

mod merge;
mod parse;

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use futures_util::FutureExt;
use futures_util::future::{LocalBoxFuture, Shared};
use ned_base::{BufferId, CancelToken, KeymapId, LanguageId, Prio, UnitId, Version, ViewId};
use ned_core::buffer::{Buffer, BufferFlags};
use ned_core::command::{ArgSpec, ArgValue, CmdResult, Invocation, StaticPlace};
use ned_core::compare;
use ned_core::editor::Editor;
use ned_core::event::hooks::HookErrors;
use ned_core::event::{EventKind, Scope, Subscription};
use ned_core::face::{ColorRef, FaceSpec};
use ned_core::keymap::layer::{self, LayerDef, LayerWhen};
use ned_core::keymap::map::{self, Predicate};
use ned_core::keymap::resolve::KeyCtx;
use ned_core::modal::state::StateKind;
use ned_core::mode::activate::set_minor;
use ned_core::mode::{Detect, ModeDef, ModeKind};
use ned_core::prompt::annotation::cells;
use ned_core::prompt::{Asker, ask};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::task::TaskScope;
use ned_core::value::{Callback, Handle, Value};
use ned_core::view::ops;
use ned_core::{AsyncCx, CmdError, CommandDef, Cx, Handler};
use ned_text::{DecorKind, DecorScope, Decoration, Gravity, StyledText, Text};
use smallvec::SmallVec;

pub use self::parse::{Conflict, Found, Keep, find, may_have_markers, resolved};

pub const MODE: &str = "merge-conflicts";
pub const MAP: &str = "merge-conflicts-in-normal";
pub const MENU: &str = "conflict";

const NAMESPACE: &str = "conflict";
const RULES: &str = "conflict-rules";

/// Leave at least this many cells of rule after a shortened label.
const MIN_RULE: usize = 3;

#[derive(Clone, Copy, Debug)]
struct Faces {
    ours: ned_base::FaceId,
    theirs: ned_base::FaceId,
    base: ned_base::FaceId,
    marker: ned_base::FaceId,
    rule: ned_base::FaceId,
    label: ned_base::FaceId,
}

type MarkerWidth = Shared<LocalBoxFuture<'static, usize>>;

#[derive(Debug, Default)]
struct Conflicts {
    list: Arc<[Conflict]>,
    path: Option<PathBuf>,
    width: Option<MarkerWidth>,
    version: Version,
    scanning: bool,
    again: bool,
    /// Keep watching after resolution so undo can reactivate the mode without a git check.
    followed: bool,
    drawn: Option<Drawn>,
}

#[derive(Debug, PartialEq, Eq)]
struct Drawn {
    version: Version,
    windows: Vec<Look>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Look {
    view: ViewId,
    cols: usize,
}

macro_rules! in_conflicts {
    ($rest:literal) => {
        concat!(
            "In a buffer with conflict markers (the merge-conflicts mode, on by itself): ",
            $rest
        )
    };
}

const COMMANDS: [crate::SyncCommand; 8] = [
    (
        "conflict.keep_ours",
        in_conflicts!("keep our version of the conflict at point (`Ours` in its menu)."),
        |cx, inv, _| keep_at_point(cx, inv, Keep::Ours),
    ),
    (
        "conflict.keep_theirs",
        in_conflicts!("keep their version of the conflict at point (`Theirs` in its menu)."),
        |cx, inv, _| keep_at_point(cx, inv, Keep::Theirs),
    ),
    (
        "conflict.keep_both",
        in_conflicts!("keep both versions of the conflict at point, ours first (`Both` in its menu)."),
        |cx, inv, _| keep_at_point(cx, inv, Keep::Both),
    ),
    (
        "conflict.keep_base",
        in_conflicts!("keep the base's version of the conflict at point (`Base` in its menu, diff3 style)."),
        |cx, inv, _| keep_at_point(cx, inv, Keep::Base),
    ),
    (
        "conflict.keep_current",
        in_conflicts!(
            "keep the version point is in, ours, the base or theirs (`The version at point` in its menu)."
        ),
        |cx, inv, _| keep_current(cx, inv),
    ),
    (
        "conflict.next",
        in_conflicts!(
            "move to the next conflict.\nUse `\\<merge-conflicts-in-normal>\\[conflict.next]` in normal or special state."
        ),
        |cx, inv, _| motion(cx, inv, true),
    ),
    (
        "conflict.previous",
        in_conflicts!(
            "move to the previous conflict.\nUse `\\<merge-conflicts-in-normal>\\[conflict.previous]` in normal or special state."
        ),
        |cx, inv, _| motion(cx, inv, false),
    ),
    (
        "conflict.menu",
        in_conflicts!(
            "open the conflict menu to keep a version or open the merge view.\n\
             Use `\\<merge-conflicts-in-normal>\\[conflict.menu]` in normal or special state."
        ),
        |cx, inv, _| {
            cx.editor().flush(inv.buffer);
            ned_core::menu::engine::open(cx, MENU)
        },
    ),
];

/// The layer supplies keys only in command states.
fn mode() -> ModeDef {
    ModeDef {
        id: ned_base::ModeId(0),
        name: Arc::from(MODE),
        kind: ModeKind::Minor { global: false },
        parent: None,
        extra_parents: SmallVec::new(),
        lighter: Some(Arc::from("Conflicts")),
        keymap: KeymapId(0),
        options: Vec::new(),
        detect: Detect::default(),
        language: None::<LanguageId>,
        initial_state: None,
        setup: None,
        teardown: None,
        globalize: None,
        owner: UnitId::default(),
        doc: Arc::from(
            "A buffer with conflict markers, on by itself: the versions tinted, the markers drawn as rules \
             naming them, \\<merge-conflicts-in-normal>\\[conflict.next] and \\[conflict.previous] go between conflicts, \
             \\[conflict.menu] opens the menu that keeps one.",
        ),
    }
}

fn in_conflicts(ctx: &KeyCtx<'_>) -> bool {
    let ed = ctx.editor();
    let on = ned_core::mode::named(ed, MODE).is_some_and(|mode| {
        ed.buffers
            .get(ctx.buffer())
            .is_some_and(|b| b.minors.contains(&mode))
    });
    on && ned_core::modal::current(ed, ctx.buffer())
        .and_then(|s| ed.reg.states.get(s))
        .is_some_and(|s| s.kind == StateKind::Command)
}

fn menu_conflict(ctx: &KeyCtx<'_>) -> Option<(Conflict, u32)> {
    let ed = ctx.editor();
    let buffer = ed.buffers.get(ctx.buffer())?;
    let state = buffer.ext.get::<Conflicts>()?;
    let line = buffer
        .text()
        .line_of(ed.views.get(ctx.view()?)?.sels.primary().head);
    let c = state.list.iter().find(|c| c.lines.contains(&line))?;
    (state.version == buffer.version()).then(|| (c.clone(), line))
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    ned_core::compare::install_keys(reg)?;
    let palette = |name: &str| Some(ColorRef::Palette(Arc::from(name)));
    let tint = |role| FaceSpec {
        bg: palette(role),
        extend: Some(true),
        ..FaceSpec::default()
    };
    let fg = |name: &str| FaceSpec {
        fg: palette(name),
        ..FaceSpec::default()
    };
    let faces = Faces {
        ours: reg.face("conflict-ours", tint("bg-green")),
        theirs: reg.face("conflict-theirs", tint("bg-accent")),
        base: reg.face("conflict-base", tint("bg-cyan")),
        marker: reg.face(
            "conflict-marker",
            FaceSpec {
                fg: palette("fg-dim"),
                ..tint("bg-alt")
            },
        ),
        // Match the default colours of `git-diff-hunk-rule` and `git-diff-hunk-context`.
        rule: reg.face("conflict-rule", fg("bg-emphasis")),
        label: reg.face("conflict-label", fg("cyan")),
    };
    reg.extension(faces);
    for ns in [NAMESPACE, RULES] {
        ned_core::decor::namespace(reg.editor(), ns);
    }
    reg.mode(mode())?;
    map::define_predicate(
        reg,
        "conflict.no_base",
        Predicate::Key(|ctx| menu_conflict(ctx).is_none_or(|(c, _)| c.base.is_none())),
    )?;
    map::define_predicate(
        reg,
        "conflict.no_version",
        Predicate::Key(|ctx| menu_conflict(ctx).is_none_or(|(c, line)| c.part_at(line).is_none())),
    )?;
    let doc = "The keys of a buffer with conflict markers, over the modal state's.";
    let keymap = map::define(reg, MAP, Some(Arc::from(doc)), None)?;
    layer::register(
        reg,
        LayerDef {
            name: Arc::from(MAP),
            priority: layer::priority::STATE + 1,
            keymap,
            when: LayerWhen::When(Predicate::Key(in_conflicts)),
            owner: Default::default(),
            registered: 0,
        },
    )?;
    for (name, doc, run) in COMMANDS {
        reg.command(CommandDef::at(
            StaticPlace::Modes(&[MODE]),
            name,
            doc,
            Handler::Sync(run),
        ))?;
    }
    merge::install(reg)?;
    let hooks: [(EventKind, Scope, crate::EventHandler); 5] = [
        (
            EventKind::Feature(Arc::from(ned_core::files::visit::VISITED)),
            Scope::Global,
            on_visited,
        ),
        (
            EventKind::Feature(Arc::from(ned_core::files::revert::REVERTED)),
            Scope::Global,
            on_reverted,
        ),
        (EventKind::BufferChanged, Scope::Global, on_changed),
        (EventKind::BufferSaved, Scope::Global, on_visited),
        (
            EventKind::ViewVisibleRange,
            Scope::ModeNamed(Arc::from(MODE)),
            on_window,
        ),
    ];
    for (kind, scope, hook) in hooks {
        reg.on(Subscription {
            id: Default::default(),
            kind,
            priority: 0,
            scope,
            once: false,
            is_async: false,
            callback: Callback::Rust(Rc::new(hook)),
            owner: reg.unit(),
        });
    }
    Ok(())
}

fn buffer_of(args: &[Value]) -> Option<BufferId> {
    match args.first() {
        Some(Value::Handle(Handle::Buffer(b))) => Some(*b),
        _ => None,
    }
}

fn is_on(cx: &mut Cx<'_>, b: BufferId) -> bool {
    let ed = cx.editor();
    ned_core::mode::named(ed, MODE)
        .is_some_and(|mode| ed.buffers.get(b).is_some_and(|b| b.minors.contains(&mode)))
}

fn on_visited(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if let Some(b) = buffer_of(args) {
        schedule(cx, b);
    }
    Ok(Value::Nil)
}

/// A checkout can change both the file's attributes and its index stages.
fn on_reverted(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if let Some(b) = buffer_of(args)
        && let Some(buffer) = cx.editor().buffers.get_mut(b)
        && let Some(state) = buffer.ext.get_mut::<Conflicts>()
    {
        state.width = None;
        state.followed = false;
        state.list = Arc::from([]);
    }
    on_visited(cx, args)
}

/// Reloading after an external merge can add conflicts while leaving the modified flag clear.
fn on_changed(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let Some(b) = buffer_of(args) else {
        return Ok(Value::Nil);
    };
    let Some(buffer) = cx.editor().buffers.get(b) else {
        return Ok(Value::Nil);
    };
    // Streamed parts are marked saved. The visit event covers the complete file.
    if buffer.flags.contains(BufferFlags::LOADING) {
        return Ok(Value::Nil);
    }
    let reread = buffer.file.is_some() && !buffer.modified();
    let followed = buffer.ext.get::<Conflicts>().is_some_and(|state| state.followed);
    if reread || followed || is_on(cx, b) {
        schedule(cx, b);
    }
    Ok(Value::Nil)
}

fn on_window(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if let Some(b) = buffer_of(args) {
        draw_rules(cx, b);
    }
    Ok(Value::Nil)
}

fn schedule(cx: &mut Cx<'_>, b: BufferId) {
    let on = is_on(cx, b);
    let ed = cx.editor();
    ed.flush(b);
    let Some(buffer) = ed.buffers.get_mut(b) else {
        return;
    };
    // After the last `<<<<<<<` disappears, stray markers can still keep the mode on.
    let text = buffer.text();
    if !on && !parse::may_have_markers(text.chunks(0..text.len())) {
        return;
    }
    let state = buffer.ext.get_or_default::<Conflicts>();
    if state.scanning {
        state.again = true;
        return;
    }
    state.scanning = true;
    cx.spawn(TaskScope::Detached, "conflicts", move |core| {
        Box::pin(async move {
            loop {
                let _ = scan(&core, b).await;
                let again = core
                    .update(|cx| {
                        let state = cx.editor().buffers.get_mut(b)?.ext.get_mut::<Conflicts>()?;
                        let again = std::mem::take(&mut state.again);
                        state.scanning = again;
                        Some(again)
                    })
                    .ok()
                    .flatten();
                if again != Some(true) {
                    return;
                }
            }
        })
    });
}

/// Status can open the merge view before the first file scan has even started.
fn marker_width(core: &AsyncCx, buffer: &mut Buffer) -> MarkerWidth {
    let path = buffer.file.as_ref().map(|f| &f.path);
    let state = buffer.ext.get_or_default::<Conflicts>();
    if state.path.as_ref() != path {
        state.path = path.cloned();
        state.width = None;
        state.followed = false;
    }
    state
        .width
        .get_or_insert_with(|| {
            let core = core.clone();
            let path = path.cloned();
            async move {
                match path {
                    Some(path) => compare::base::file_marker_size(&core, &path, &CancelToken::detached())
                        .await
                        .unwrap_or(7),
                    None => 7,
                }
            }
            .boxed_local()
            .shared()
        })
        .clone()
}

fn current_width(buffer: &Buffer, lookup: &MarkerWidth) -> bool {
    buffer.ext.get::<Conflicts>().is_some_and(|s| {
        s.path.as_ref() == buffer.file.as_ref().map(|f| &f.path)
            && s.width.as_ref().is_some_and(|width| width.ptr_eq(lookup))
    })
}

/// Check git to avoid treating fixtures as conflicts. Allow unknown status
/// for merges outside a work tree.
async fn scan(core: &AsyncCx, b: BufferId) -> Result<(), CmdError> {
    let found = core.update(|cx| {
        let ed = cx.editor();
        ed.flush(b);
        let buffer = ed.buffers.get_mut(b)?;
        let width = marker_width(core, buffer);
        let followed = buffer.ext.get::<Conflicts>().is_some_and(|state| state.followed);
        let file = buffer.file.as_ref().map(|f| f.path.clone());
        Some((buffer.text().clone(), buffer.version(), followed, file, width))
    })?;
    let Some((text, version, followed, file, lookup)) = found else {
        return Ok(());
    };
    let (width, allowed) = futures_util::join!(lookup.clone(), async {
        match &file {
            _ if followed => true,
            Some(path) => compare::base::unmerged(core, path, &CancelToken::detached()).await != Some(false),
            None => false,
        }
    });
    let found = core
        .services()
        .cpu
        .run(Prio::Interactive, CancelToken::detached(), move |_| {
            parse::find_with_size(&text.slice(0..text.len()).to_cow(), width)
        })
        .await
        .map_err(|_| CmdError::Cancelled)?;
    core.update(|cx| take(cx, b, found, version, allowed, &lookup))?;
    Ok(())
}

/// Only a complete conflict turns the mode on, but stray markers keep it on.
fn take(cx: &mut Cx<'_>, b: BufferId, found: Found, version: Version, allowed: bool, lookup: &MarkerWidth) {
    let was_on = is_on(cx, b);
    let ed = cx.editor();
    let Some(faces) = ed.ext.get::<Faces>().copied() else {
        return;
    };
    let ns = ned_core::decor::namespace(ed, NAMESPACE);
    let Some(buffer) = ed.buffers.get_mut(b) else {
        return;
    };
    if buffer.version() != version || !current_width(buffer, lookup) {
        // Stale line numbers would misplace decorations.
        if let Some(state) = buffer.ext.get_mut::<Conflicts>() {
            state.again = true;
        }
        return;
    }
    let on = allowed && (!found.conflicts.is_empty() || was_on && !found.stray.is_empty());
    let decorations = if on {
        tints(buffer.text(), &found, faces)
    } else {
        Vec::new()
    };
    buffer.derived().decor.replace(ns, None, decorations);
    let state = buffer.ext.get_or_default::<Conflicts>();
    state.list = if on {
        Arc::from(found.conflicts)
    } else {
        Arc::from([])
    };
    state.version = version;
    state.followed |= on;
    if on != was_on {
        switched(cx, b, on);
    }
    draw_rules(cx, b);
    merge::follow(cx, b);
}

fn switched(cx: &mut Cx<'_>, b: BufferId, on: bool) {
    if let Some(mode) = ned_core::mode::named(cx.editor(), MODE) {
        let _ = set_minor(cx, b, mode, on, HookErrors::Report);
    }
    if !on {
        offer_stage(cx, b);
    }
}

/// Tints are shared. Marker rules depend on each window's width.
fn tints(text: &Text, found: &Found, faces: Faces) -> Vec<Decoration> {
    let lines_of = |lines: &std::ops::Range<u32>| {
        let start = text.line_range(lines.start).start;
        start..text.line_range(lines.end.saturating_sub(1).max(lines.start)).end
    };
    let mut out = Vec::new();
    let mut markers = Vec::new();
    let mut tint = |lines: &std::ops::Range<u32>, face| {
        if !lines.is_empty() {
            out.push(decoration(lines_of(lines), DecorKind::LineFace { face }));
        }
    };
    for &line in &found.stray {
        tint(&(line..line + 1), faces.marker);
        // Over the syntax faces, which may take a marker for an error.
        markers.push(decoration(
            text.line_range(line),
            DecorKind::Highlight { face: faces.marker },
        ));
    }
    for c in &found.conflicts {
        tint(&c.ours, faces.ours);
        if let Some(base) = &c.base {
            tint(base, faces.base);
        }
        tint(&c.theirs, faces.theirs);
    }
    out.extend(markers);
    out
}

fn decoration(range: std::ops::Range<usize>, kind: DecorKind) -> Decoration {
    Decoration {
        range,
        kind,
        priority: 80,
        scope: DecorScope::Buffer,
        gravity: (Gravity::Left, Gravity::Left),
        evaporate: false,
        data: None,
    }
}

fn draw_rules(cx: &mut Cx<'_>, b: BufferId) {
    let ed = cx.editor();
    ed.flush(b);
    let Some(faces) = ed.ext.get::<Faces>().copied() else {
        return;
    };
    let ns = ned_core::decor::namespace(ed, RULES);
    let Some(buffer) = ed.buffers.get(b) else {
        return;
    };
    let Some(state) = buffer.ext.get::<Conflicts>() else {
        return;
    };
    if state.version != buffer.version() {
        return;
    }
    let text = buffer.text();
    let drawn = (!state.list.is_empty()).then(|| Drawn {
        version: state.version,
        windows: ed
            .views
            .iter()
            .filter(|(_, v)| v.buffer == b)
            .map(|(view, v)| {
                let cols = v
                    .visible
                    .as_ref()
                    .map_or(v.layout.text_cols(), |shown| shown.text_cols);
                Look {
                    view,
                    cols: cols as usize,
                }
            })
            .collect(),
    });
    if state.drawn == drawn {
        return;
    }
    let decorations = drawn
        .iter()
        .flat_map(|d| &d.windows)
        .flat_map(|look| rules(text, &state.list, look, faces))
        .collect();
    let Some(buffer) = ed.buffers.get_mut(b) else {
        return;
    };
    buffer.derived().decor.replace(ns, None, decorations);
    buffer.ext.get_or_default::<Conflicts>().drawn = drawn;
}

fn rules(text: &Text, list: &[Conflict], look: &Look, faces: Faces) -> Vec<Decoration> {
    let mut out = Vec::new();
    for c in list {
        let markers = [
            Some((c.lines.start, Some("ours"))),
            c.base.as_ref().map(|base| (base.start - 1, Some("base"))),
            Some((c.theirs.start - 1, None)),
            Some((c.lines.end - 1, Some("theirs"))),
        ];
        for (line, name) in markers.into_iter().flatten() {
            out.push(rule(text, line, name, look, faces));
        }
    }
    out
}

fn rule(text: &Text, line: u32, name: Option<&str>, look: &Look, faces: Faces) -> Decoration {
    // Reserve one cell for the cursor at line end.
    let room = look.cols.saturating_sub(1);
    let range = text.line_range(line);
    let marker = text.slice(range.clone()).to_cow();
    let own = marker.split_once(' ').map_or("", |(_, name)| name.trim());
    // Truncate only the label so the rule stays on one row.
    let most = room.saturating_sub(cells("── ") + cells(" ") + MIN_RULE);
    let label = match (name, own) {
        (None, _) => String::new(),
        (Some(name), "") => name.to_owned(),
        (Some(name), own) => match most.saturating_sub(cells(name) + cells(" ()")) {
            0 => name.to_owned(),
            width => format!("{name} ({})", cut(own, width)),
        },
    };
    let (lead, gap) = if label.is_empty() {
        ("", "")
    } else {
        ("── ", " ")
    };
    let fill = room.saturating_sub(cells(lead) + cells(&label) + cells(gap));
    let mut shown = String::new();
    let mut spans = Vec::new();
    for (part, face) in [
        (lead, faces.rule),
        (&label, faces.label),
        (gap, faces.rule),
        (&"─".repeat(fill), faces.rule),
    ] {
        let at = shown.len() as u32;
        shown.push_str(part);
        if !part.is_empty() {
            spans.push((at..shown.len() as u32, face));
        }
    }
    let shown = StyledText {
        text: Arc::from(shown),
        faces: Arc::from(spans),
    };
    Decoration {
        range,
        kind: DecorKind::Conceal {
            replacement: Some(shown),
        },
        priority: 80,
        scope: DecorScope::View(look.view),
        gravity: (Gravity::Left, Gravity::Left),
        evaporate: true,
        data: None,
    }
}

fn cut(text: &str, width: usize) -> Cow<'_, str> {
    if cells(text) <= width {
        return Cow::Borrowed(text);
    }
    let mut out = String::new();
    let mut used = 0;
    for c in text.chars() {
        used += cells(c.encode_utf8(&mut [0; 4]));
        if used + cells("…") > width {
            break;
        }
        out.push(c);
    }
    out.push('…');
    Cow::Owned(out)
}

fn fresh(cx: &mut Cx<'_>, b: BufferId) -> Result<Arc<[Conflict]>, CmdError> {
    let ed = cx.editor();
    ed.flush(b);
    let buffer = ed
        .buffers
        .get(b)
        .ok_or_else(|| CmdError::user("The buffer is gone"))?;
    let state = buffer
        .ext
        .get::<Conflicts>()
        .filter(|s| !s.list.is_empty())
        .ok_or_else(|| CmdError::user("No conflicts in this buffer"))?;
    if state.version != buffer.version() {
        schedule(cx, b);
        return Err(CmdError::user("The conflicts are being found again; try again"));
    }
    Ok(Arc::clone(&state.list))
}

fn keep_conflict(cx: &mut Cx<'_>, b: BufferId, i: usize, keep: Keep) -> CmdResult {
    let list = fresh(cx, b)?;
    let c = list.get(i).ok_or_else(|| CmdError::user("No such conflict"))?;
    let kept = c.kept(keep).ok_or_else(|| {
        CmdError::user("This conflict has no base: git's merge.conflictStyle diff3 writes it")
    })?;
    let ed = cx.editor();
    let text = ed
        .buffers
        .get(b)
        .ok_or_else(|| CmdError::user("The buffer is gone"))?
        .text();
    let whole = compare::model::line_bytes(text, &c.lines);
    let mut lines = String::new();
    for range in &kept {
        lines.push_str(&text.slice(compare::model::line_bytes(text, range)).to_cow());
    }
    cx.edit(b)
        .and_then(|mut tx| tx.replace(whole, &lines))
        .map_err(|err| CmdError::user(err.to_string()))?;
    schedule(cx, b);
    Ok(())
}

fn at_point(cx: &mut Cx<'_>, inv: &Invocation) -> Result<(Conflict, usize, u32), CmdError> {
    let list = fresh(cx, inv.buffer)?;
    let ed = cx.editor();
    let head = ed.views.get(inv.view).map_or(0, |v| v.sels.primary().head);
    let line = ed.buffers.get(inv.buffer).map_or(0, |b| b.text().line_of(head));
    let i = list
        .iter()
        .position(|c| c.lines.contains(&line))
        .ok_or_else(|| CmdError::user("No conflict at point"))?;
    Ok((list[i].clone(), i, line))
}

fn keep_at_point(cx: &mut Cx<'_>, inv: &Invocation, keep: Keep) -> CmdResult {
    let (_, i, _) = at_point(cx, inv)?;
    keep_conflict(cx, inv.buffer, i, keep)
}

fn keep_current(cx: &mut Cx<'_>, inv: &Invocation) -> CmdResult {
    let (c, i, line) = at_point(cx, inv)?;
    let keep = c
        .part_at(line)
        .ok_or_else(|| CmdError::user("Point is on a marker: move into the version to keep"))?;
    keep_conflict(cx, inv.buffer, i, keep)
}

fn motion(cx: &mut Cx<'_>, inv: &Invocation, forward: bool) -> CmdResult {
    let list = fresh(cx, inv.buffer)?;
    let ed = cx.editor();
    let head = ed.views.get(inv.view).map_or(0, |v| v.sels.primary().head);
    let text = ed
        .buffers
        .get(inv.buffer)
        .ok_or_else(|| CmdError::user("The buffer is gone"))?
        .text();
    let line = text.line_of(head);
    let found = if forward {
        list.iter().position(|c| c.lines.start > line)
    } else {
        list.iter().rposition(|c| c.lines.start < line)
    };
    let i = found.ok_or_else(|| {
        CmdError::user(if forward {
            "No later conflict"
        } else {
            "No earlier conflict"
        })
    })?;
    let at = text.line_range(list[i].lines.start).start;
    if let Some(v) = ed.views.get_mut(inv.view) {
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
    ed.message(format!("Conflict {} of {}", i + 1, list.len()));
    Ok(())
}

fn offer_stage(cx: &mut Cx<'_>, b: BufferId) {
    let ed = cx.editor();
    if let Some(window) = merge::result_window(ed, b) {
        let _ = ops::select(ed, window);
    }
    ed.flush(b);
    let Some(buffer) = ed.buffers.get(b) else {
        return;
    };
    let version = buffer.version();
    let pane = merge::pane(ed, b);
    let name = buffer.name().to_string();
    let Some(file) = buffer.file.as_ref().map(|f| f.path.clone()) else {
        ed.message_literal(format!("No conflicts left in {name}"));
        merge::resolved_all(cx, b);
        return;
    };
    // Don't let a background resolution take keystrokes from the focused buffer.
    let asker = Asker::focused(ed, CancelToken::detached())
        .filter(|asker| ed.views.get(asker.origin).is_some_and(|v| v.buffer == b));
    let Some(asker) = asker else {
        ed.message_literal(format!("No conflicts left in {name}"));
        merge::resolved_all(cx, b);
        return;
    };
    cx.spawn(TaskScope::Detached, "conflicts staged", move |core| {
        Box::pin(async move {
            let mut version = version;
            let result = ask_to_stage(&core, b, &name, &file, &mut version, asker).await;
            let _ = core.update(|cx| {
                let said = match result {
                    Stage::SavedOnly(reason) => {
                        cx.editor()
                            .message_literal(format!("Saved {name} but could not stage it: {reason}"));
                        return;
                    }
                    Stage::Finished(message) => message,
                };
                if resolution_modified(cx.editor(), b, &file, version).is_none()
                    || merge::pane(cx.editor(), b) != pane
                {
                    return;
                }
                if let Some(said) = said {
                    cx.editor().message_literal(said);
                }
                merge::resolved_all(cx, b);
            });
        })
    });
}

// A reply to the stage prompt applies only to the file and revision offered.
fn resolution_modified(ed: &mut Editor, b: BufferId, file: &Path, version: Version) -> Option<bool> {
    ed.flush(b);
    let buffer = ed.buffers.get(b)?;
    (buffer.version() == version && buffer.file.as_ref()?.path == file).then(|| buffer.modified())
}

enum Stage {
    Finished(Option<String>),
    SavedOnly(String),
}

/// Only the offered resolution may start the save. Its hooks can change the revision,
/// so the checks after saving follow the snapshot that actually reached disk.
async fn ask_to_stage(
    core: &AsyncCx,
    b: BufferId,
    name: &str,
    file: &Path,
    version: &mut Version,
    asker: Asker,
) -> Stage {
    let cancel = CancelToken::detached();
    if compare::base::unmerged(core, file, &cancel).await != Some(true) {
        return Stage::Finished(Some(format!("No conflicts left in {name}")));
    }
    let current = |version| {
        core.update(|cx| resolution_modified(cx.editor(), b, file, version))
            .ok()
            .flatten()
    };
    if current(*version).is_none() {
        return Stage::Finished(None);
    }
    let spec = ArgSpec::YesNo {
        prompt: Arc::from(format!("No conflicts left in {name}: save and stage it? ")),
    };
    let Ok(ArgValue::Bool(true)) = ask(core, asker, &spec, None).await else {
        return Stage::Finished(None);
    };
    if current(*version).is_none() || compare::base::unmerged(core, file, &cancel).await != Some(true) {
        return Stage::Finished(None);
    }
    let Some(modified) = current(*version) else {
        return Stage::Finished(None);
    };
    if modified {
        // The save offers the interrupt key until the write starts. A stopped save must not stage.
        let quit = CancelToken::quit_scoped(&core.services().interrupt.quit);
        let receipt = match ned_core::files::save::save_with_receipt(core, b, &quit).await {
            Ok(Some(receipt)) => receipt,
            Ok(None) => return Stage::Finished(None),
            Err(CmdError::Cancelled) => return Stage::Finished(Some(CmdError::Quit.to_string())),
            Err(err) => return Stage::Finished(Some(err.to_string())),
        };
        *version = receipt.version;
        if receipt.path != file || current(*version) != Some(false) {
            return Stage::SavedOnly("the buffer changed".into());
        }
        if compare::base::unmerged(core, file, &cancel).await != Some(true) {
            return Stage::SavedOnly("Git did not report an unmerged file".into());
        }
        if current(*version) != Some(false) {
            return Stage::SavedOnly("the buffer changed".into());
        }
    }
    match compare::base::stage(core, file, &cancel).await {
        Ok(()) => Stage::Finished(Some(format!("Staged {name}"))),
        Err(err) if modified => Stage::SavedOnly(err.to_string()),
        Err(err) => Stage::Finished(Some(err.to_string())),
    }
}

#[cfg(test)]
mod tests;
