// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Directory listings can show a chain of single entries after the directory's name.
//! Visiting the chain opens its deepest directory. Empty directories are dimmed unless marked,
//! even when `dir.collapse` is off. The option also controls chains in archive listings.

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Weak};

use futures_util::future::{LocalBoxFuture, join_all};
use ned_base::{BufferId, CancelToken, FaceId, ItemKey, Pos, SubId, UnitId, ViewId};
use ned_core::event::bus::{Scope, Subscription};
use ned_core::event::kinds::EventKind;
use ned_core::face::FaceSpec;
use ned_core::list::{self, EditTarget, Item, ListBehavior, LocusWords, Visit};
use ned_core::option::opt;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::TaskScope;
use ned_core::value::{Callback, Handle, Value};
use ned_core::view::ops::visible_windows;
use ned_core::{AsyncCx, CmdError, CmdResult, Cx, Editor};
use ned_platform::fs::{DirChildren, FileKind, Vfs};
use ned_platform::watch::{ChangeKind, Depth, FsSink, WatchSpec, WatchSub};
use ned_text::{CursorRel, DecorKind, DecorScope, Decoration, Gravity, Side, StyledText};
use rustc_hash::{FxHashMap, FxHashSet};
use smallvec::SmallVec;

use crate::buffer::{self, EntryLine, Spot};
use crate::listing::{Entry, Tree, key_of_rel};
use crate::look;

pub const DIR_FACE: &str = "dir-collapse-dir";

pub const FILE_FACE: &str = "dir-collapse-file";

pub const EMPTY_FACE: &str = "dir-collapse-empty-dir";

const SEPARATOR: char = '|';

ned_core::declare_options! {
    /// Whether directory listings collapse single entries: a directory holding a single entry shows the
    /// chain of single entries below it after its name, `a|b|c`, and visiting it goes to the deepest
    /// directory of the chain. Applies to directory and archive listings as soon as the option changes.
    pub COLLAPSE: bool = "dir.collapse", default false, scopes GLOBAL, flags PERSIST, example true,
        apply option_changed;
}

pub(crate) fn on(ed: &Editor) -> bool {
    opt(ed, COLLAPSE, BufferId::default(), ViewId::default())
}

fn option_changed(cx: &mut Cx<'_>, _args: &[Value]) -> Result<Value, CmdError> {
    let listings: Vec<BufferId> = buffer::all(cx.editor()).map(|(b, _)| b).collect();
    for b in listings {
        let args = [Value::Handle(Handle::Buffer(b))];
        disable(cx, &args)?;
        enable(cx, &args)?;
        redecorate(cx, b);
    }
    crate::archive::listing::redecorate_all(cx.editor());
    Ok(Value::Nil)
}

const NAMESPACE: &str = "dirvish-collapse";

/// The dimming draws over the names' own faces.
const PRIORITY: i32 = 100;

/// The longest chain read: a loop of links to directories ends there.
const MAX_DEPTH: usize = 64;

/// Keep watches this many lines beyond the visible range.
const MARGIN: u32 = 64;

/// Above this limit, keep only probes near visible rows.
const PROBES_KEPT: usize = 4096;

/// Rows to probe on either side of point before the first layout.
const UNLAID_ROWS: u32 = 100;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Probe {
    Empty,
    Chain {
        names: Vec<String>,
        deepest: PathBuf,
        /// Whether the last is a directory.
        dir: bool,
    },
    Plain,
}

pub async fn probe(vfs: &dyn Vfs, dir: &Path, chains: bool, cancel: &CancelToken) -> Probe {
    if !chains {
        return if !cancel.is_cancelled() && vfs.entry_count(dir, 1).await.is_ok_and(|n| n == 0) {
            Probe::Empty
        } else {
            Probe::Plain
        };
    }
    let mut path = dir.to_path_buf();
    let mut names = Vec::new();
    for _ in 0..MAX_DEPTH {
        if cancel.is_cancelled() {
            break;
        }
        let (name, kind) = match vfs.dir_children(&path).await {
            Ok(DirChildren::Only(name, kind)) => (name, kind),
            Ok(DirChildren::Empty) if names.is_empty() => return Probe::Empty,
            _ => break,
        };
        path.push(&name);
        let dir = match kind {
            FileKind::Dir => true,
            FileKind::Symlink => vfs.stat(&path).await.is_ok_and(|s| s.kind == FileKind::Dir),
            FileKind::File | FileKind::Other => false,
        };
        names.push(name.to_string_lossy().into_owned());
        if !dir {
            return Probe::Chain {
                names,
                deepest: path,
                dir: false,
            };
        }
    }
    if names.is_empty() {
        Probe::Plain
    } else {
        Probe::Chain {
            names,
            deepest: path,
            dir: true,
        }
    }
}

pub fn chain_text(names: &[String], dir: bool, faces: Faces, name: &NameFaces) -> StyledText {
    let mut text = String::new();
    for part in names {
        text.push(SEPARATOR);
        text.push_str(part);
    }
    let last = names.last().map_or(0, String::len);
    let split = u32::try_from(text.len() - last).unwrap_or(u32::MAX);
    let end = u32::try_from(text.len()).unwrap_or(u32::MAX);
    let (tail, dirs) = if dir {
        (faces.dir, end)
    } else {
        (faces.file, split)
    };
    // A face listed earlier lies over the later ones.
    let over = name.over.iter().map(|&face| (0..end, face));
    let under = name.under.map(|face| (0..dirs, face));
    StyledText {
        text: Arc::from(text),
        faces: over
            .chain([(0..split, faces.dir), (split..end, tail)])
            .chain(under)
            .collect(),
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NameFaces {
    /// Marked line tint and mark face, topmost first.
    pub over: SmallVec<[FaceId; 2]>,
    /// Under the separators and the directories: an unmarked name's face.
    pub under: Option<FaceId>,
}

fn name_faces(ed: &Editor, line: &EntryLine) -> NameFaces {
    let face = |mark| ed.ext.get::<buffer::Faces>()?.name(&line.tag.entry, mark);
    match line.mark {
        Some(mark) => NameFaces {
            over: look::mark_tint(ed, mark).into_iter().chain(face(mark)).collect(),
            under: None,
        },
        None => NameFaces {
            over: SmallVec::new(),
            under: face(' '),
        },
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Faces {
    pub dir: FaceId,
    pub file: FaceId,
    pub empty: FaceId,
}

struct Collapsed {
    root: PathBuf,
    /// The listing the probes are fresh for (a weak reference keeps its address from being reused).
    tree: Weak<Tree>,
    /// The flag indicates whether the probe is fresh for the current listing.
    probes: FxHashMap<PathBuf, (Probe, bool)>,
    /// Directories being read and whether a watch invalidated the read.
    pending: FxHashMap<PathBuf, bool>,
    cancel: CancelToken,
    watches: FxHashMap<PathBuf, (Vec<PathBuf>, Vec<WatchSub>)>,
    stale: bool,
    sub: SubId,
    /// Whether the buffer's list behaviour is ours ([`Deepest`]).
    wrapped: bool,
    chains: bool,
}

impl Collapsed {
    fn probe_for(&self, entry: &Entry) -> Option<&Probe> {
        if !probed(entry) {
            return None;
        }
        self.probes.get(&entry.path).map(|(probe, _)| probe)
    }

    /// Reuse chains during a refresh only while their paths still name directories.
    fn renew(&mut self, root: &Path, tree: &Arc<Tree>) {
        if self.root != root {
            root.clone_into(&mut self.root);
            self.probes.clear();
            self.watches.clear();
        }
        self.probes.retain(|path, (_, fresh)| {
            *fresh = false;
            path.strip_prefix(root)
                .ok()
                .and_then(|rel| tree.get(&key_of_rel(rel)))
                .is_some_and(|entry| probed(entry))
        });
        self.watches.retain(|path, _| self.probes.contains_key(path));
        self.tree = Arc::downgrade(tree);
        self.pending.clear();
        self.cancel.cancel();
        self.cancel = CancelToken::detached();
    }
}

/// A refresh can replace a directory off screen or before the next render.
pub(crate) fn listed(ed: &mut Editor, buf: BufferId) {
    let Some(d) = buffer::state(ed, buf).filter(|d| d.is_dir_listing()) else {
        return;
    };
    let (root, tree) = (d.root.clone(), Arc::clone(&d.tree));
    if let Some(state) = ed.buffers.get_mut(buf).and_then(|b| b.ext.get_mut::<Collapsed>()) {
        state.renew(&root, &tree);
    }
}

struct Listings {
    owner: UnitId,
    epoch: Option<u64>,
    windows: FxHashSet<(ViewId, BufferId)>,
}

pub(crate) fn enable(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let Some(Value::Handle(Handle::Buffer(buf))) = args.first() else {
        return Ok(Value::Nil);
    };
    let buf = *buf;
    let ed = cx.editor();
    if ed
        .buffers
        .get(buf)
        .is_none_or(|b| b.ext.get::<Collapsed>().is_some())
    {
        return Ok(Value::Nil);
    }
    let chains = on(ed);
    let owner = match ed.ext.get::<Listings>() {
        Some(listings) => listings.owner,
        None => {
            let unit = ed.units.open("dir collapse");
            ed.ext.insert(Listings {
                owner: unit,
                epoch: None,
                windows: FxHashSet::default(),
            });
            unit
        }
    };
    let sub = ed.subscribe(Subscription {
        id: SubId::default(),
        kind: EventKind::ViewVisibleRange,
        priority: 0,
        scope: Scope::Buffer(buf),
        once: false,
        is_async: false,
        callback: Callback::Rust(Rc::new(visible_range)),
        owner,
    });
    let inner = list::behavior_of(ed, buf);
    let Some(b) = ed.buffers.get_mut(buf) else {
        return Ok(Value::Nil);
    };
    let wrapped = match inner {
        Some(inner) if chains && b.items.behavior.is_none() => {
            b.items.behavior = Some(Rc::new(Deepest(inner)));
            true
        }
        _ => false,
    };
    b.ext.insert(Collapsed {
        root: PathBuf::new(),
        tree: Weak::new(),
        probes: FxHashMap::default(),
        pending: FxHashMap::default(),
        cancel: CancelToken::detached(),
        watches: FxHashMap::default(),
        stale: false,
        sub,
        wrapped,
        chains,
    });
    Ok(Value::Nil)
}

pub(crate) fn disable(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let Some(Value::Handle(Handle::Buffer(buf))) = args.first() else {
        return Ok(Value::Nil);
    };
    let ed = cx.editor();
    let ns = ned_core::decor::namespace(ed, NAMESPACE);
    let Some(b) = ed.buffers.get_mut(*buf) else {
        return Ok(Value::Nil);
    };
    let Some(state) = b.ext.remove::<Collapsed>() else {
        return Ok(Value::Nil);
    };
    state.cancel.cancel();
    if state.wrapped {
        b.items.behavior = None;
    }
    b.derived().decor.replace(ns, None, Vec::new());
    ed.reg.subscriptions.remove(state.sub);
    Ok(Value::Nil)
}

pub(crate) fn deepest(ed: &Editor, buf: BufferId, entry: &Entry) -> Option<PathBuf> {
    let state = ed.buffers.get(buf)?.ext.get::<Collapsed>()?;
    let Probe::Chain { deepest, dir, .. } = state.probe_for(entry)? else {
        return None;
    };
    let dir = if *dir {
        deepest.as_path()
    } else {
        deepest.parent()?
    };
    (dir != entry.path).then(|| dir.to_path_buf())
}

fn probed(entry: &Entry) -> bool {
    entry.is_dir && !entry.is_dots() && !entry.broken
}

/// Run in the same turn as the render so chains never disappear for a frame.
pub(crate) fn redecorate(cx: &mut Cx<'_>, buf: BufferId) {
    let ed = cx.editor();
    if ed
        .buffers
        .get(buf)
        .is_none_or(|b| b.ext.get::<Collapsed>().is_none())
    {
        return;
    }
    for (first, last) in about_to_show(ed, buf) {
        shown(cx, buf, first, last);
    }
}

/// [`buffer::release_frame`] waits for visible probes.
pub(crate) fn probing(ed: &Editor, buf: BufferId) -> bool {
    ed.buffers
        .get(buf)
        .and_then(|b| b.ext.get::<Collapsed>())
        .is_some_and(|state| !state.pending.is_empty())
}

fn visible_range(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if let (Some(Value::Handle(Handle::Buffer(buf))), Some(Value::Int(first)), Some(Value::Int(last))) =
        (args.first(), args.get(2), args.get(3))
    {
        let line = |n: &i64| u32::try_from(*n).unwrap_or(u32::MAX);
        shown(cx, *buf, line(first), line(last));
    }
    Ok(Value::Nil)
}

/// `first..=last` is zero-based.
fn shown(cx: &mut Cx<'_>, buf: BufferId, first: u32, last: u32) {
    let ed = cx.editor();
    let Some(d) = buffer::state(ed, buf).filter(|d| d.is_dir_listing()) else {
        return;
    };
    let (root, tree) = (d.root.clone(), Arc::clone(&d.tree));
    let lines = buffer::entries_on(ed, buf, first.saturating_add(1), last.saturating_add(1));
    let Some(state) = ed.buffers.get_mut(buf).and_then(|b| b.ext.get_mut::<Collapsed>()) else {
        return;
    };
    if !Weak::ptr_eq(&state.tree, &Arc::downgrade(&tree)) {
        state.renew(&root, &tree);
    }
    let wanted: Vec<PathBuf> = lines
        .iter()
        .filter_map(|line| tree.get(&line.tag.entry.key))
        .filter(|entry| probed(entry))
        .filter(|entry| {
            !state.pending.contains_key(&entry.path)
                && state.probes.get(&entry.path).is_none_or(|(_, fresh)| !fresh)
        })
        .map(|entry| entry.path.clone())
        .collect();
    state
        .pending
        .extend(wanted.iter().cloned().map(|path| (path, false)));
    let (cancel, chains) = (state.cancel.clone(), state.chains);
    let tree = Arc::downgrade(&tree);
    decorate(ed, buf, &lines);
    prune(ed, buf);
    if wanted.is_empty() {
        return;
    }
    let vfs = Arc::clone(&cx.services().vfs);
    cx.spawn(TaskScope::Detached, "dir.collapse", move |core| {
        Box::pin(async move {
            let probes = join_all(wanted.iter().map(|dir| probe(&*vfs, dir, chains, &cancel))).await;
            let probes = wanted.into_iter().zip(probes).collect();
            let _ = core.update(|cx| settled(cx, buf, &tree, &cancel, probes));
        })
    });
}

/// Keep existing watches because each new one requests a rescan and another probe.
fn settled(
    cx: &mut Cx<'_>,
    buf: BufferId,
    tree: &Weak<Tree>,
    cancel: &CancelToken,
    probes: Vec<(PathBuf, Probe)>,
) {
    if !cancel.is_cancelled() {
        keep(cx, buf, tree, probes);
    }
    buffer::release_frame(cx, buf);
}

fn keep(cx: &mut Cx<'_>, buf: BufferId, tree: &Weak<Tree>, mut probes: Vec<(PathBuf, Probe)>) {
    let ed = cx.editor();
    ed.flush(buf);
    let near = near(ed, buf);
    let Some(state) = ed.buffers.get_mut(buf).and_then(|b| b.ext.get_mut::<Collapsed>()) else {
        return;
    };
    if !Weak::ptr_eq(&state.tree, tree) {
        return;
    }
    // Discard stale results before they can replace a chain or its watches.
    let count = probes.len();
    probes.retain(|(path, _)| state.pending.remove(path) == Some(false));
    let retry = probes.len() != count;
    let renewed: Vec<(PathBuf, Vec<PathBuf>)> = probes
        .iter()
        .filter(|(path, _)| near.contains(path))
        .map(|(path, probe)| (path, watched(path, probe)))
        .filter(|(path, dirs)| state.watches.get(*path).is_none_or(|(old, _)| old != dirs))
        .map(|(path, dirs)| (path.clone(), dirs))
        .collect();
    let watches: Vec<(PathBuf, Vec<PathBuf>, Vec<WatchSub>)> = renewed
        .into_iter()
        .map(|(path, dirs)| {
            let subs = watch(cx, buf, &path, &dirs);
            (path, dirs, subs)
        })
        .collect();
    let ed = cx.editor();
    let Some(state) = ed.buffers.get_mut(buf).and_then(|b| b.ext.get_mut::<Collapsed>()) else {
        return;
    };
    for (path, probe) in probes {
        let fresh = near.contains(&path) || matches!(probe, Probe::Plain);
        state.probes.insert(path, (probe, fresh));
    }
    for (path, dirs, subs) in watches {
        if dirs.is_empty() {
            state.watches.remove(&path);
        } else {
            state.watches.insert(path, (dirs, subs));
        }
    }
    for (first, last) in about_to_show(ed, buf) {
        let lines = buffer::entries_on(ed, buf, first.saturating_add(1), last.saturating_add(1));
        decorate(ed, buf, &lines);
    }
    if retry {
        read_again(cx, buf);
    }
}

fn near(ed: &Editor, buf: BufferId) -> FxHashSet<PathBuf> {
    windows_of(ed, buf)
        .into_iter()
        .flat_map(|(first, last)| {
            let from = first.saturating_sub(MARGIN).saturating_add(1);
            buffer::entries_on(ed, buf, from, last.saturating_add(MARGIN).saturating_add(1))
        })
        .filter(|line| probed(&line.tag.entry))
        .map(|line| line.tag.entry.path.clone())
        .collect()
}

/// Once a watch is dropped, recheck the row when it returns to view.
fn prune(ed: &mut Editor, buf: BufferId) {
    let idle = ed
        .buffers
        .get(buf)
        .and_then(|b| b.ext.get::<Collapsed>())
        .is_none_or(|state| state.watches.is_empty() && state.probes.len() <= PROBES_KEPT);
    if idle {
        return;
    }
    let near = near(ed, buf);
    let Some(state) = ed.buffers.get_mut(buf).and_then(|b| b.ext.get_mut::<Collapsed>()) else {
        return;
    };
    let Collapsed { watches, probes, .. } = state;
    watches.retain(|path, _| {
        let keep = near.contains(path);
        if !keep && let Some((_, fresh)) = probes.get_mut(path) {
            *fresh = false;
        }
        keep
    });
    if probes.len() > PROBES_KEPT {
        probes.retain(|path, _| near.contains(path));
    }
}

/// A switch or close changes routing, but sends no visible range to the listing left behind.
fn sync_windows(cx: &mut Cx<'_>) {
    let ed = cx.editor();
    let epoch = ed.route().load();
    let Some(listings) = ed.ext.get_mut::<Listings>() else {
        return;
    };
    if listings.epoch.replace(epoch) == Some(epoch) {
        return;
    }
    let before = std::mem::take(&mut listings.windows);
    let now: FxHashSet<_> = visible_windows(ed)
        .into_iter()
        .filter_map(|view| {
            let buf = ed.views.get(view)?.buffer;
            buffer::state(ed, buf)?.is_dir_listing().then_some((view, buf))
        })
        .collect();
    for &(_, buf) in before.difference(&now) {
        ed.flush(buf);
        prune(ed, buf);
    }
    // A returning tab can still have the same range, so redisplay need not send it again.
    for &(view, buf) in now.difference(&before) {
        if let Some(range) = cx.editor().views.get(view).and_then(|v| v.visible) {
            cx.editor().flush(buf);
            shown(cx, buf, range.first_line, range.last_line);
        }
    }
    if let Some(listings) = cx.editor().ext.get_mut::<Listings>() {
        listings.windows = now;
    }
}

fn windows_of(ed: &Editor, buf: BufferId) -> Vec<(u32, u32)> {
    visible_windows(ed)
        .into_iter()
        .filter_map(|view| ed.views.get(view))
        .filter(|v| v.buffer == buf)
        .filter_map(|v| v.visible)
        .map(|r| (r.first_line, r.last_line))
        .collect()
}

/// Include rows around point before `view.visible_range` reports the new viewport.
fn about_to_show(ed: &Editor, buf: BufferId) -> Vec<(u32, u32)> {
    let mut ranges = windows_of(ed, buf);
    let Some(text) = ed.buffers.get(buf).map(|b| b.text()) else {
        return ranges;
    };
    for (_, v) in ed.views.iter().filter(|(_, v)| v.buffer == buf) {
        let line = text.line_of(v.sels.primary().head);
        let rows = match v.layout.rows() {
            0 => UNLAID_ROWS,
            rows => rows,
        };
        ranges.push((line.saturating_sub(rows), line.saturating_add(rows)));
    }
    ranges
}

fn watched(entry: &Path, probe: &Probe) -> Vec<PathBuf> {
    match probe {
        Probe::Plain => Vec::new(),
        Probe::Empty => vec![entry.to_owned()],
        Probe::Chain { deepest, dir, .. } => {
            let mut dirs: Vec<_> = deepest
                .ancestors()
                .skip(usize::from(!dir))
                .take_while(|p| p.starts_with(entry))
                .map(Path::to_path_buf)
                .collect();
            dirs.reverse();
            dirs
        }
    }
}

fn watch(cx: &mut Cx<'_>, buf: BufferId, entry: &Path, dirs: &[PathBuf]) -> Vec<WatchSub> {
    // Pruning still needs the paths to mark remote rows stale when they leave the window.
    if ned_platform::fs::ssh::is_remote(entry) {
        return Vec::new();
    }
    let services = cx.services();
    dirs.iter()
        .cloned()
        .map(|root| {
            let (sender, entry) = (services.core.clone(), entry.to_path_buf());
            let sink: FsSink = Arc::new(move |batch| {
                let entries_changed = batch
                    .changes
                    .iter()
                    .any(|change| !matches!(change.kind, ChangeKind::Modified | ChangeKind::Metadata));
                if !entries_changed && !batch.rescan {
                    return;
                }
                let entry = entry.clone();
                sender.apply("dir.collapse-watch", move |cx| {
                    changed(cx, buf, &entry, entries_changed)
                });
            });
            let spec = WatchSpec {
                root,
                depth: Depth::Dir,
                filter: None,
                debounce: buffer::WATCH_DEBOUNCE,
                max_latency: buffer::WATCH_LATENCY,
            };
            services.watch.subscribe(spec, sink)
        })
        .collect()
}

/// Coalesce changes in one turn because a page of watches can all report at once.
fn changed(cx: &mut Cx<'_>, buf: BufferId, entry: &Path, entries_changed: bool) {
    let Some(state) = cx
        .editor()
        .buffers
        .get_mut(buf)
        .and_then(|b| b.ext.get_mut::<Collapsed>())
    else {
        return;
    };
    if entries_changed {
        // Neither a visit nor the next render may use the old chain.
        state.probes.remove(entry);
    } else if let Some((_, fresh)) = state.probes.get_mut(entry) {
        // A new watch always asks for a rescan. Keep the chain visible until it returns.
        *fresh = false;
    }
    if let Some(invalidated) = state.pending.get_mut(entry) {
        *invalidated = true;
    }
    if std::mem::replace(&mut state.stale, true) {
        return;
    }
    cx.spawn(TaskScope::Detached, "dir.collapse-changed", move |core| {
        Box::pin(async move {
            let _ = core.update(|cx| read_again(cx, buf));
        })
    });
}

fn read_again(cx: &mut Cx<'_>, buf: BufferId) {
    let ed = cx.editor();
    ed.flush(buf);
    let Some(state) = ed.buffers.get_mut(buf).and_then(|b| b.ext.get_mut::<Collapsed>()) else {
        return;
    };
    state.stale = false;
    for (first, last) in windows_of(ed, buf) {
        shown(cx, buf, first, last);
    }
}

pub(crate) fn decorate(ed: &mut Editor, buf: BufferId, lines: &[EntryLine]) {
    let (Some(first), Some(last)) = (lines.first(), lines.last()) else {
        return;
    };
    let Some(faces) = ed.ext.get::<Faces>().copied() else {
        return;
    };
    let names_drawn: Vec<NameFaces> = lines.iter().map(|line| name_faces(ed, line)).collect();
    let ns = ned_core::decor::namespace(ed, NAMESPACE);
    let Some(b) = ed.buffers.get_mut(buf) else {
        return;
    };
    let Some(state) = b.ext.get::<Collapsed>() else {
        return;
    };
    let text = b.text();
    // Through the last line's break, which the last chain covers.
    let within = first.start..(text.line_range(text.line_of(last.start)).end + 1).min(text.len());
    let decorations: Vec<Decoration> = lines
        .iter()
        .zip(&names_drawn)
        .filter_map(|(line, drawn)| {
            let probe = state.probe_for(&line.tag.entry)?;
            let name = line.start + line.tag.name.start..line.start + line.tag.name.end;
            match probe {
                Probe::Empty if line.mark.is_none() => Some(dimmed(name, faces.empty)),
                Probe::Chain { names, dir, .. } => {
                    let after = (name.end + 1).min(text.len());
                    Some(chained(name.end..after, chain_text(names, *dir, faces, drawn)))
                }
                Probe::Empty | Probe::Plain => None,
            }
        })
        .collect();
    b.derived().decor.replace(ns, Some(within), decorations);
}

fn dimmed(name: std::ops::Range<Pos>, face: FaceId) -> Decoration {
    Decoration {
        priority: PRIORITY,
        ..Decoration::highlight(name, face)
    }
}

/// Cover the following line break so deleting the line also removes its chain.
fn chained(after: std::ops::Range<Pos>, text: StyledText) -> Decoration {
    Decoration {
        range: after,
        kind: DecorKind::Inline {
            text,
            side: Side::Before,
            cursor: CursorRel::AfterText,
        },
        priority: 0,
        scope: DecorScope::Buffer,
        // Text typed at the name's end stays before the chain, lines inserted below stay out of it.
        gravity: (Gravity::Right, Gravity::Left),
        evaporate: true,
        data: None,
    }
}

struct Deepest(Rc<dyn ListBehavior>);

impl ListBehavior for Deepest {
    fn visit(
        &self,
        core: AsyncCx,
        buf: BufferId,
        item: ItemKey,
        how: Visit,
    ) -> LocalBoxFuture<'static, CmdResult> {
        let inner = Rc::clone(&self.0);
        Box::pin(async move {
            let deepest = core.read(|r| {
                let ed = r.editor();
                buffer::tag_of(ed, buf, item).and_then(|tag| deepest(ed, buf, &tag.entry))
            })?;
            match deepest {
                Some(dir) => core.update(|cx| visit_dir(cx, buf, dir, how))?,
                None => inner.visit(core, buf, item, how).await,
            }
        })
    }

    fn up(&self, core: AsyncCx, buf: BufferId) -> LocalBoxFuture<'static, CmdResult> {
        self.0.up(core, buf)
    }

    fn refine(&self, core: AsyncCx, buf: BufferId, item: ItemKey) -> LocalBoxFuture<'static, CmdResult> {
        self.0.refine(core, buf, item)
    }

    fn skip(&self, item: &Item) -> bool {
        self.0.skip(item)
    }

    fn landing(&self, ed: &Editor, buf: BufferId, item: ItemKey) -> Option<Pos> {
        self.0.landing(ed, buf, item)
    }

    fn line_moves(&self) -> bool {
        self.0.line_moves()
    }

    fn click(
        &self,
        cx: AsyncCx,
        buf: BufferId,
        item: ItemKey,
        button: list::index::MouseButton,
        clicks: u8,
    ) -> LocalBoxFuture<'static, Result<bool, CmdError>> {
        self.0.click(cx, buf, item, button, clicks)
    }

    fn click_follows_link(&self) -> bool {
        self.0.click_follows_link()
    }

    fn editable(&self) -> Option<Rc<dyn EditTarget>> {
        self.0.editable()
    }

    fn locus_words(&self, ed: &Editor, buf: BufferId) -> Option<LocusWords> {
        self.0.locus_words(ed, buf)
    }
}

fn visit_dir(cx: &mut Cx<'_>, buf: BufferId, dir: PathBuf, how: Visit) -> CmdResult {
    match how {
        Visit::Here => {
            let view = list::target::selected_window(cx.editor())
                .ok_or_else(|| CmdError::user("No window to show it in"))?;
            buffer::navigate(cx, view, buf, dir, Spot::FirstFile)
        }
        how => buffer::open(cx, dir, how, Spot::FirstFile).map(drop),
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    reg.background("dir.collapse", sync_windows);
    let shadow = FaceSpec {
        inherit: reg.editor().reg.faces.id("shadow").into_iter().collect(),
        ..FaceSpec::default()
    };
    let faces = Faces {
        dir: reg.face(DIR_FACE, FaceSpec::default()),
        file: reg.face(FILE_FACE, FaceSpec::default()),
        empty: reg.face(EMPTY_FACE, shadow),
    };
    reg.extension(faces);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_rows_keep_their_dependencies_without_local_watches() {
        let mut h = ned_app::headless::Harness::new(Default::default()).unwrap();
        let entry = Path::new("/ssh:host:/project/sub");
        let child = entry.join("child");
        let chain = Probe::Chain {
            names: vec!["child".into()],
            deepest: child.clone(),
            dir: true,
        };
        assert_eq!(watched(entry, &Probe::Empty), [entry.to_owned()]);
        let dirs = watched(entry, &chain);
        assert_eq!(dirs, [entry.to_owned(), child]);
        h.update(|cx| assert!(watch(cx, BufferId::default(), entry, &dirs).is_empty()));
    }

    #[test]
    fn watches_keep_native_components_even_when_the_display_is_lossy() {
        let entry = Path::new("/a");
        let name = ned_platform::test_tools::not_unicode("caf", "");
        let child = entry.join(&name);
        let probe = Probe::Chain {
            names: vec![name.to_string_lossy().into_owned(), "end".to_owned()],
            deepest: child.join("end"),
            dir: false,
        };
        assert_eq!(watched(entry, &probe), [entry.to_owned(), child]);
    }
}
