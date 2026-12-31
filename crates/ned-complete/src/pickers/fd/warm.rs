// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::collections::{BTreeMap, BTreeSet};

use ned_core::Editor;
use ned_core::event::kinds::EventKind;
use ned_core::runtime::TaskHandle;

use super::walk::Flight;
use super::*;

const SETTLE: Duration = Duration::from_millis(250);

#[derive(Default)]
struct Warm {
    /// The route and project-cache generations used to find the visible roots.
    checked: Option<(u64, u64)>,
    visible: BTreeMap<PathBuf, IgnoreMode>,
    held: BTreeMap<PathBuf, Rc<Directory>>,
    pending: BTreeSet<PathBuf>,
    delay: Option<TaskHandle>,
    running: Option<Arc<Flight>>,
}

fn visible_projects(ed: &Editor) -> BTreeMap<PathBuf, IgnoreMode> {
    ed.frames
        .values()
        .filter_map(|frame| frame.tab())
        .flat_map(ned_core::view::Tab::windows)
        .filter_map(|v| {
            let id = ed.views.get(v)?.buffer;
            let b = ed.buffers.get(id)?;
            ned_core::files::sync::state(ed, id)?;
            if ned_platform::fs::ssh::is_remote(&b.dir) {
                return None;
            }
            let root = ned_core::project::root::cached_root(ed, &b.dir)??;
            let flags = opt(ed, FLAGS, id, v);
            let split = session::split_flags(&flags, MAPPED, VALUED);
            session::unmapped_flag(&split, MAPPED, VALUED)
                .is_none()
                .then(|| (root.dir, ignore_mode(&split)))
        })
        .collect()
}

/// Check the route epoch before redisplay so ordinary edits don't wake the core
/// for a viewport notification.
fn refresh(cx: &mut Cx<'_>) {
    let ed = cx.editor();
    let generations = (ed.route().load(), ed.projects.generation());
    if ed.ext.get_or_default::<Warm>().checked.replace(generations) == Some(generations) {
        return;
    }
    let enabled = session::option(ed, LISTING_PREWARM.name).unwrap_or(true);
    let visible = if enabled {
        visible_projects(ed)
    } else {
        BTreeMap::new()
    };
    let warm = ed.ext.get_or_default::<Warm>();
    if visible == warm.visible {
        return;
    }
    warm.held.retain(|root, _| {
        visible
            .get(root)
            .is_some_and(|mode| Some(mode) == warm.visible.get(root))
    });
    warm.pending.retain(|root| visible.contains_key(root));
    warm.pending.extend(
        visible
            .keys()
            .filter(|root| !warm.held.contains_key(*root))
            .cloned(),
    );
    warm.visible = visible;
    schedule(cx);
}

pub(super) fn verify(cx: &mut Cx<'_>, root: PathBuf, mode: IgnoreMode) {
    if let Some(warm) = cx.editor().ext.get_mut::<Warm>()
        && warm.held.contains_key(&root)
        && warm.visible.get(&root) == Some(&mode)
    {
        warm.pending.insert(root);
        schedule(cx);
    }
}

fn schedule(cx: &mut Cx<'_>) {
    let warm = cx.editor().ext.get_or_default::<Warm>();
    if let Some(task) = warm.delay.take() {
        task.cancel();
    }
    if !warm.pending.is_empty() {
        let at = cx.services().clock.now() + SETTLE;
        let task = cx.spawn(TaskScope::Detached, "files.listing_prewarm", move |core| {
            Box::pin(async move {
                core.sleep_until(at).await;
                let _ = core.update(|cx| {
                    cx.editor().ext.get_or_default::<Warm>().delay = None;
                    start_next(cx);
                });
            })
        });
        cx.editor().ext.get_or_default::<Warm>().delay = Some(task);
    }
}

fn start_next(cx: &mut Cx<'_>) {
    loop {
        let warm = cx.editor().ext.get_or_default::<Warm>();
        if warm.delay.is_some() || warm.running.is_some() {
            return;
        }
        let Some(root) = warm.pending.pop_first() else {
            return;
        };
        let mode = warm.visible[&root];
        let dir = Directory::get(cx, &root, mode);
        let walk = dir.start(cx, Prio::Background);
        let warm = cx.editor().ext.get_or_default::<Warm>();
        warm.held.insert(root, dir);
        if let Walk::Listing(flight) = walk {
            warm.running = Some(flight);
        }
    }
}

pub(super) fn finished(cx: &mut Cx<'_>, flight: &Arc<Flight>) {
    if let Some(warm) = cx.editor().ext.get_mut::<Warm>()
        && warm.running.as_ref().is_some_and(|f| Arc::ptr_eq(f, flight))
    {
        warm.running = None;
        start_next(cx);
    }
}

pub(super) fn install(reg: &mut Registrar<'_>) {
    reg.background("files.listing_prewarm", refresh);
    let mut events = vec![
        EventKind::Feature(Arc::from(ned_core::files::visit::VISITED)),
        EventKind::Feature(Arc::from(ned_core::files::visit::RENAMED)),
        EventKind::Feature(Arc::from(ned_core::project::config::LOADED_EVENT)),
    ];
    for name in [LISTING_PREWARM.name, FLAGS.name] {
        if let Some(id) = reg.editor().reg.options.id(name) {
            events.push(EventKind::OptionChanged(id));
        }
    }
    for event in events {
        super::super::subscribe(reg, event, |cx, _| {
            cx.editor().ext.get_or_default::<Warm>().checked = None;
            Ok(Value::Nil)
        });
    }
}
