// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Open buffers share marker subscriptions along their walks. A change only visits
//! buffers whose walk crossed that directory. A nested project has no dependency on its parent.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use ned_base::BufferId;
use ned_platform::fs::ssh;
use ned_platform::watch::{Depth, FsSink, WatchSpec, WatchSub};

use super::{Entry, ProjectRoot, config, root};
use crate::event::{EventKind, Scope, Subscription};
use crate::files::context::FileContext;
use crate::registry::Registrar;
use crate::runtime::Services;
use crate::value::{Callback, Handle, Value};
use crate::{CmdError, Cx, Editor, TaskScope};

#[derive(Default)]
struct Tracking {
    dirs: HashMap<PathBuf, Observed>,
    buffers: HashMap<BufferId, Tracked>,
    /// In-flight watch walks. A change during a walk requests one more pass.
    refreshing: HashMap<PathBuf, bool>,
}

struct Observed {
    /// Keep the first buffer's spelling for display because the map key is folded on Windows.
    dir: PathBuf,
    buffers: HashSet<BufferId>,
    watches: Vec<WatchSub>,
}

struct Tracked {
    levels: Vec<PathBuf>,
    confirmed: bool,
    root: Option<PathBuf>,
}

impl Tracking {
    fn start_refresh(&mut self, key: &Path) -> bool {
        if !self.dirs.contains_key(key) {
            return false;
        }
        if let Some(again) = self.refreshing.get_mut(key) {
            *again = true;
            return false;
        }
        self.refreshing.insert(key.to_path_buf(), false);
        true
    }

    fn finish_refresh(&mut self, key: &Path) -> bool {
        if self.dirs.contains_key(key) && self.refreshing.get_mut(key).is_some_and(std::mem::take) {
            return true;
        }
        self.refreshing.remove(key);
        false
    }

    fn release(&mut self, id: BufferId, keep: &[PathBuf]) {
        let Some(old) = self.buffers.remove(&id) else {
            return;
        };
        for (level, key) in old.levels.into_iter().enumerate() {
            if keep.get(level) == Some(&key) {
                continue;
            }
            if let Some(dir) = self.dirs.get_mut(&key) {
                dir.buffers.remove(&id);
                if dir.buffers.is_empty() {
                    self.dirs.remove(&key);
                }
            }
        }
    }
}

fn visible(ed: &Editor) -> bool {
    crate::server::current(ed).is_some()
}

pub(crate) fn windows_changed(ed: &Editor) {
    if let Some(tracking) = ed.ext.get::<Tracking>() {
        let shown = visible(ed);
        for dir in tracking.dirs.values() {
            for watch in &dir.watches {
                watch.set_visible(shown);
            }
        }
    }
}

fn subscribe(services: &Services, dir: &Path, markers: &[Arc<str>], shown: bool) -> Vec<WatchSub> {
    if ssh::is_remote(dir) || markers.is_empty() {
        return Vec::new();
    }
    // Watch each component so replacing a marker's containing directory
    // also rechecks the original candidate, even if that directory was missing.
    let mut entries: HashMap<PathBuf, HashSet<PathBuf>> = HashMap::new();
    for marker in markers {
        let path = dir.join(&**marker);
        for entry in path.ancestors().take_while(|entry| *entry != dir) {
            if let (Some(parent), Some(name)) = (entry.parent(), entry.file_name()) {
                entries
                    .entry(parent.to_path_buf())
                    .or_default()
                    .insert(root::key(Path::new(name)).into_owned());
            }
        }
    }
    let sender = services.core.clone();
    let dir = dir.to_path_buf();
    let sink: FsSink = Arc::new(move |_| {
        let dir = dir.clone();
        sender.apply("project.watch", move |cx| {
            let key = root::key(&dir).into_owned();
            if !cx.editor().ext.get_or_default::<Tracking>().start_refresh(&key) {
                return;
            }
            cx.spawn(TaskScope::Detached, "project.refresh", move |core| {
                Box::pin(async move {
                    loop {
                        let _ = root::discover(&core, &dir, root::Search::Watched).await;
                        let again = core
                            .update(|cx| cx.editor().ext.get_or_default::<Tracking>().finish_refresh(&key));
                        if !matches!(again, Ok(true)) {
                            break;
                        }
                    }
                })
            });
        });
    });
    entries
        .into_iter()
        .map(|(root, names)| {
            let spec = WatchSpec {
                root,
                depth: Depth::Shallow,
                filter: Some(Arc::new(move |path| {
                    path.file_name()
                        .is_some_and(|name| names.contains(root::key(Path::new(name)).as_ref()))
                })),
                debounce: crate::files::sync::DEBOUNCE,
                max_latency: Duration::from_millis(250),
            };
            let watch = services.watch.subscribe(spec, sink.clone());
            watch.set_visible(shown);
            watch
        })
        .collect()
}

pub fn track(cx: &mut Cx<'_>, id: BufferId) {
    if let Some(root) = bind(cx, id) {
        load(cx, root);
    }
}

fn bind(cx: &mut Cx<'_>, id: BufferId) -> Option<ProjectRoot> {
    let services = cx.services().clone();
    let ed = cx.editor();
    let buffer = ed.buffers.get(id)?;
    let file = buffer.file.is_some();
    let dir = root::absolute(ed, &buffer.dir);
    let answer = ed.projects.lookup(&dir);
    let confirmed = answer.is_some();
    let project = answer.flatten().cloned();
    let root = project.as_ref().map(|p| p.dir.clone());
    let markers = root::markers(ed);
    let mut levels = Vec::new();
    for path in root::ancestors(&dir) {
        let key = root::key(path).into_owned();
        let entry = ed.projects.entry(&key);
        if entry == Some(&Entry::Ceiling) {
            break;
        }
        // Include the first unknown directory so its first publication
        // extends this buffer's dependencies up to the discovered root.
        let inherit = entry == Some(&Entry::Parent);
        levels.push(key);
        if !inherit {
            break;
        }
    }
    if let Some(context) = ed
        .buffers
        .get_mut(id)
        .and_then(|b| b.ext.get_mut::<FileContext>())
    {
        context.project.clone_from(&project);
    }
    let shown = visible(ed);
    let tracking = ed.ext.get_or_default::<Tracking>();
    let previous = tracking
        .buffers
        .get(&id)
        .filter(|t| t.confirmed)
        .map(|t| t.root.clone());
    if tracking
        .buffers
        .get(&id)
        .is_some_and(|old| old.levels == levels && old.root == root && old.confirmed == confirmed)
    {
        return None;
    }
    tracking.release(id, &levels);
    for (key, path) in levels.iter().zip(dir.ancestors()) {
        let observed = tracking.dirs.entry(key.clone()).or_insert_with(|| Observed {
            dir: path.to_path_buf(),
            buffers: HashSet::new(),
            watches: subscribe(&services, path, &markers, shown),
        });
        observed.buffers.insert(id);
    }
    tracking.buffers.insert(
        id,
        Tracked {
            levels,
            confirmed,
            root: root.clone(),
        },
    );
    if let Some(old) = previous.filter(|old| *old != root) {
        let arg = old.map_or(Value::Nil, |path| {
            Value::Str(ned_platform::path::shown(&path).into())
        });
        cx.emit(EventKind::Feature(root::CHANGED.into()), Some(id), vec![arg]);
        return project.filter(|_| file);
    }
    None
}

pub(super) fn affected(ed: &Editor, key: &Path, ids: &mut HashSet<BufferId>) {
    if let Some(observed) = ed.ext.get::<Tracking>().and_then(|t| t.dirs.get(key)) {
        ids.extend(&observed.buffers);
    }
}

pub(super) fn refresh(cx: &mut Cx<'_>, ids: HashSet<BufferId>) {
    let roots: HashSet<_> = ids.into_iter().filter_map(|id| bind(cx, id)).collect();
    for root in roots {
        load(cx, root);
    }
}

fn load(cx: &mut Cx<'_>, root: ProjectRoot) {
    cx.spawn(TaskScope::Detached, "project.load", move |core| {
        Box::pin(async move {
            let _ = config::load(&core, &root).await;
        })
    });
}

/// A revisit or an explicit revert is also a refresh on hosts without file notifications.
pub fn revisit(cx: &mut Cx<'_>, id: BufferId) {
    let Some(dir) = cx.editor().buffers.get(id).map(|b| b.dir.clone()) else {
        return;
    };
    cx.spawn(TaskScope::Detached, "project.revisit", move |core| {
        Box::pin(async move {
            if root::find_root(&core, &dir).await.is_err() {
                return;
            }
            let _ = core.update(|cx| {
                let ed = cx.editor();
                if ed.buffers.get(id).is_some_and(|b| b.dir == dir) {
                    track(cx, id);
                }
            });
        })
    });
}

fn killed(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if let Some(Value::Handle(Handle::Buffer(id))) = args.first() {
        cx.editor().ext.get_or_default::<Tracking>().release(*id, &[]);
    }
    Ok(Value::Nil)
}

fn changed(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if let Some(Value::Handle(Handle::Buffer(id))) = args.first() {
        revisit(cx, *id);
    }
    Ok(Value::Nil)
}

fn markers_changed(cx: &mut Cx<'_>, _: &[Value]) -> Result<Value, CmdError> {
    let services = cx.services().clone();
    let ed = cx.editor();
    let markers = root::markers(ed);
    let shown = visible(ed);
    let Some(tracking) = ed.ext.get_mut::<Tracking>() else {
        return Ok(Value::Nil);
    };
    for observed in tracking.dirs.values_mut() {
        observed.watches = subscribe(&services, &observed.dir, &markers, shown);
    }
    let ids: Vec<_> = tracking.buffers.keys().copied().collect();
    for id in ids {
        revisit(cx, id);
    }
    Ok(Value::Nil)
}

pub(super) fn install(reg: &mut Registrar<'_>) {
    type Hook = fn(&mut Cx<'_>, &[Value]) -> Result<Value, CmdError>;
    let mut hooks = vec![
        (EventKind::BufferKilled, killed as Hook),
        (EventKind::Feature(crate::files::visit::RENAMED.into()), changed),
        (EventKind::Feature(crate::files::revert::REVERTED.into()), changed),
    ];
    if let Some(id) = reg.editor().reg.options.id(root::ROOT_MARKERS.name) {
        hooks.push((EventKind::OptionChanged(id), markers_changed));
    }
    for (kind, callback) in hooks {
        reg.on(Subscription {
            id: Default::default(),
            kind,
            priority: 0,
            scope: Scope::Global,
            once: false,
            is_async: false,
            callback: Callback::Rust(Rc::new(callback)),
            owner: reg.unit(),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hidden_quick_terminal_does_not_keep_marker_watches_visible() {
        use crate::server::{detach, quick_toggle, tests::TestCore};

        let t = TestCore::new();
        let main = t.read(|ed| ed.focused_frame().unwrap());
        let _started = t.noted_starter();
        t.update(|cx| {
            let ed = cx.editor();
            let buffer = ed.views[ed.focused_view(main).unwrap()].buffer;
            track(cx, buffer);
        });
        let shown = || {
            t.read(|ed| {
                let tracking = ed.ext.get::<Tracking>().unwrap();
                let dir = tracking.dirs.values().next().unwrap();
                dir.watches[0].is_visible()
            })
        };
        t.update(quick_toggle).unwrap();
        t.update(quick_toggle).unwrap();
        assert!(shown());
        assert!(t.update(|cx| detach(cx, main)));
        assert!(!shown());
        t.update(quick_toggle).unwrap();
        assert!(shown());
        t.update(quick_toggle).unwrap();
        assert!(!shown());
    }

    #[test]
    fn slow_marker_checks_coalesce_per_directory_without_losing_a_change() {
        let mut tracking = Tracking::default();
        let a = Path::new("/a");
        let b = Path::new("/b");
        for dir in [a, b] {
            tracking.dirs.insert(
                dir.into(),
                Observed {
                    dir: dir.into(),
                    buffers: HashSet::new(),
                    watches: Vec::new(),
                },
            );
        }
        assert!(tracking.start_refresh(a));
        assert!(!tracking.start_refresh(a));
        assert!(!tracking.start_refresh(a));
        assert!(tracking.start_refresh(b));
        assert!(!tracking.finish_refresh(b));
        assert!(tracking.finish_refresh(a));
        assert!(!tracking.finish_refresh(a));
        assert!(tracking.start_refresh(a));
        assert!(!tracking.start_refresh(a));
        tracking.dirs.remove(a);
        assert!(!tracking.finish_refresh(a));
        assert!(tracking.refreshing.is_empty());
    }
}
