// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::borrow::Cow;
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fmt::Write as _;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use crate::editor::Affected;
use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, ItemKey, JobId, TimerId};
use ned_proc::{JobInfo, Owner};
use ned_text::{HistoryPolicy, SelectionSet};

use crate::buffer::provider::{BufferProvider, Refresh};
use crate::buffer::{BufferKind, BufferSpec};
use crate::command::args::Args;
use crate::command::def::{CmdError, CmdResult, CommandDef, Handler};
use crate::command::invocation::Invocation;
use crate::cx::{AsyncCx, Cx};
use crate::edit::{Caps, Origin};
use crate::editor::Editor;
use crate::list::index::{Item, ItemKind};
use crate::mode::activate;
use crate::registry::{RegisterError, Registrar};
use crate::view::{DisplayAction, DisplayParams, display_buffer};

pub const JOBS_BUFFER: &str = "jobs";

pub const JOBS_KIND: &str = "jobs";

const TITLES: &str = "    PID  TTY  OWNER                      TIME  COMMAND\n";

/// An opener may execute a file. Pass addresses from programs or documents through
/// [`crate::link::open_address`]. Success means launch only. On Unix the launcher
/// appears in `jobs` until it exits. Windows openers are unlisted.
pub async fn open_detached(
    core: &AsyncCx,
    opener: &[OsString],
    target: &OsStr,
    cwd: PathBuf,
    owner: &'static str,
) -> CmdResult {
    let Some((program, first)) = opener.split_first() else {
        return Err(CmdError::user("No program is set to open it with"));
    };
    // The opener runs on this machine even when the buffer's directory is on a remote host.
    let cwd = if ned_platform::fs::ssh::is_remote(&cwd) {
        std::env::temp_dir()
    } else {
        cwd
    };
    core.services()
        .jobs
        .open_detached(program, first, target, cwd, Owner::Feature(owner))
        .await
        .map_err(|err| CmdError::user(format!("Cannot open {}: {err}", target.to_string_lossy())))
}

pub fn list_id(ed: &Editor) -> Option<BufferId> {
    let id = ed.ext.get::<WatchedJobs>()?.buffer?;
    ed.buffers.get(id)?.ext.get::<JobsProvider>()?;
    Some(id)
}

struct JobsProvider;

impl BufferProvider for JobsProvider {
    fn refresh(
        &self,
        cx: AsyncCx,
        buf: BufferId,
        _why: Refresh,
    ) -> LocalBoxFuture<'static, Result<(), CmdError>> {
        Box::pin(async move { cx.update(|cx| render(cx, buf))? })
    }

    fn describe(&self) -> Cow<'static, str> {
        Cow::Borrowed("the job list")
    }
}

fn owner_name(ed: &Editor, owner: &Owner) -> String {
    match owner {
        Owner::Buffer(b) => ed
            .buffers
            .get(*b)
            .map_or_else(|| "(killed buffer)".to_owned(), |b| b.name().to_string()),
        Owner::Feature(name) => (*name).to_owned(),
        Owner::Unit(_) => "configuration".to_owned(),
        Owner::Api(_) => "api caller".to_owned(),
        Owner::Task(_) => "task".to_owned(),
        Owner::Session(_) => "agent session".to_owned(),
        Owner::Editor => "editor".to_owned(),
    }
}

fn elapsed(d: Duration) -> String {
    let s = d.as_secs();
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{:02}:{:02}", s / 60, s % 60)
    }
}

fn line(info: &JobInfo, owner: &str, now: SystemTime) -> String {
    let pid = info.pid.map_or_else(|| "-".to_owned(), |p| p.to_string());
    let tty = if info.pty { "pty" } else { "-" };
    let time = elapsed(now.duration_since(info.started).unwrap_or_default());
    let mut out = String::with_capacity(64 + info.label.len());
    let owner = owner.replace(char::is_control, " ");
    let label = info.label.replace(char::is_control, " ");
    let _ = writeln!(out, "{pid:>7}  {tty:<3}  {owner:<24} {time:>6}  {label}");
    out
}

/// A visible row keeps its item as its PID and elapsed time change.
#[derive(Default)]
struct Rows(HashMap<JobId, (ItemKey, JobInfo)>);

#[derive(Default)]
struct WatchedJobs {
    buffer: Option<BufferId>,
    observer: Option<Arc<ned_proc::jobs::JobObserver>>,
    pending: Affected<JobId>,
    timer: Option<TimerId>,
}

fn render(cx: &mut Cx<'_>, buf: BufferId) -> CmdResult {
    refresh_rows(cx, buf, Affected::All)
}

fn refresh_rows(cx: &mut Cx<'_>, buf: BufferId, changed: Affected<JobId>) -> CmdResult {
    let service = cx.services().jobs.clone();
    let ed = cx.editor();
    ed.flush(buf);
    let buffer = ed
        .buffers
        .get(buf)
        .ok_or_else(|| CmdError::user("The job list was killed"))?;
    let updates: Vec<_> = match changed {
        Affected::All => {
            let mut jobs: Vec<_> = service
                .list()
                .into_iter()
                .map(|job| (job.id, Some(job)))
                .collect();
            let live: std::collections::HashSet<_> = jobs.iter().map(|(id, _)| *id).collect();
            if let Some(rows) = buffer.ext.get::<Rows>() {
                jobs.extend(
                    rows.0
                        .keys()
                        .filter(|id| !live.contains(id))
                        .map(|&id| (id, None)),
                );
            }
            jobs
        }
        Affected::Keys(ids) => ids.into_iter().map(|id| (id, service.info(id))).collect(),
    };
    apply_jobs(cx, buf, updates, SystemTime::now())
}

fn apply_jobs(
    cx: &mut Cx<'_>,
    buf: BufferId,
    updates: Vec<(JobId, Option<JobInfo>)>,
    now: SystemTime,
) -> CmdResult {
    let err = |err: crate::edit::EditError| CmdError::user(err.to_string());
    let ed = cx.editor();
    ed.flush(buf);
    if ed.buffers.get(buf).is_some_and(|b| b.text().is_empty()) {
        cx.edit_with(buf, Origin::Provider, Caps::WRITABLE | Caps::NO_UNDO)
            .and_then(|mut tx| tx.insert(0, TITLES))
            .map_err(err)?;
    }
    for (id, info) in updates {
        let ed = cx.editor();
        ed.flush(buf);
        let buffer = ed
            .buffers
            .get(buf)
            .ok_or_else(|| CmdError::user("The job list was killed"))?;
        let key = buffer
            .ext
            .get::<Rows>()
            .and_then(|rows| rows.0.get(&id))
            .map(|(key, _)| *key);
        match (info, key) {
            (Some(info), key) => {
                let text = line(&info, &owner_name(ed, &info.owner), now);
                let key = if let Some(key) = key {
                    crate::list::update_row(cx, buf, key, text.trim_end_matches('\n'))?;
                    key
                } else {
                    let start = buffer.text().len();
                    cx.edit_with(buf, Origin::Provider, Caps::WRITABLE | Caps::NO_UNDO)
                        .and_then(|mut tx| tx.insert(start, &text))
                        .map_err(err)?;
                    let ed = cx.editor();
                    ed.flush(buf);
                    let Some(b) = ed.buffers.get_mut(buf) else {
                        continue;
                    };
                    let mut item = Item::new(ItemKind::Entry);
                    if let Owner::Buffer(owner) = info.owner {
                        item = item.with_target(crate::list::Target::Buffer(owner));
                    }
                    b.items.push(start..start + text.len() - 1, item)
                };
                if let Some(b) = cx.editor().buffers.get_mut(buf) {
                    b.ext.get_or_default::<Rows>().0.insert(id, (key, info));
                }
            }
            (None, Some(key)) => {
                let Some(range) = buffer.items.range(key) else {
                    continue;
                };
                let end = range.end + 1;
                let last = end == buffer.text().len();
                let previous = buffer
                    .items
                    .preceding(key, |_, _| true)
                    .and_then(|k| buffer.items.range(k));
                let views: Vec<_> = ed
                    .views
                    .iter()
                    .filter(|(_, v)| v.buffer == buf && (range.start..end).contains(&v.sels.primary().head))
                    .map(|(id, _)| id)
                    .collect();
                cx.edit_with(buf, Origin::Provider, Caps::WRITABLE | Caps::NO_UNDO)
                    .and_then(|mut tx| tx.delete(range.start..end))
                    .map_err(err)?;
                let ed = cx.editor();
                ed.flush(buf);
                if let Some(b) = ed.buffers.get_mut(buf) {
                    b.items.remove(key);
                    b.ext.get_or_default::<Rows>().0.remove(&id);
                }
                let at = if last {
                    previous.map_or(TITLES.len(), |r| r.start)
                } else {
                    range.start
                };
                for view in views {
                    if let Some(v) = ed.views.get_mut(view) {
                        v.sels = SelectionSet::new(at);
                    }
                }
            }
            (None, None) => {}
        }
    }
    Ok(())
}

/// Refreshes only the renamed owner's jobs. Even a hidden list can be read by name.
fn owner_renamed(cx: &mut Cx<'_>, args: &[crate::Value]) -> Result<crate::Value, CmdError> {
    let Some(crate::Value::Handle(crate::Handle::Buffer(owner))) = args.first() else {
        return Ok(crate::Value::Nil);
    };
    let ed = cx.editor();
    if let Some(buf) = list_id(ed)
        && let Some(rows) = ed.buffers.get(buf).and_then(|b| b.ext.get::<Rows>())
    {
        let mut changed = Affected::default();
        for (_, info) in rows.0.values() {
            if info.owner == Owner::Buffer(*owner) {
                changed.insert(info.id);
            }
        }
        if !changed.is_empty() {
            refresh_rows(cx, buf, changed)?;
        }
    }
    Ok(crate::Value::Nil)
}

/// Subscribe before the snapshot to catch jobs exiting during first display.
fn refresh_visible(cx: &mut Cx<'_>) {
    let ed = cx.editor();
    let Some(buf) = ed.ext.get::<WatchedJobs>().and_then(|w| w.buffer) else {
        return;
    };
    if !crate::view::ops::visibly_showing(ed, buf) {
        let w = ed.ext.get_or_default::<WatchedJobs>();
        w.observer = None;
        w.pending = Affected::default();
        if let Some(timer) = w.timer.take() {
            ed.timers.cancel(timer);
        }
        return;
    }
    if ed.ext.get::<WatchedJobs>().is_some_and(|w| w.observer.is_none()) {
        let sender = cx.services().core.clone();
        let observer: Arc<ned_proc::jobs::JobObserver> = Arc::new(move |job| {
            sender.apply("jobs.changed", move |cx| {
                if let Some(w) = cx.editor().ext.get_mut::<WatchedJobs>() {
                    w.pending.insert(job);
                }
            });
        });
        cx.services().jobs.observe(&observer);
        let w = cx.editor().ext.get_or_default::<WatchedJobs>();
        w.observer = Some(observer);
        w.pending = Affected::All;
    }
    let changed = std::mem::take(&mut cx.editor().ext.get_or_default::<WatchedJobs>().pending);
    if changed.is_empty() {
        return;
    }
    if let Err(err) = refresh_rows(cx, buf, changed) {
        cx.editor().report_error("job list", &err);
    }
    let due = cx.services().clock.now() + Duration::from_secs(1);
    let ed = cx.editor();
    let live = ed
        .buffers
        .get(buf)
        .and_then(|b| b.ext.get::<Rows>())
        .is_some_and(|r| !r.0.is_empty());
    let w = ed.ext.get_or_default::<WatchedJobs>();
    if live && w.timer.is_none() {
        let tick = crate::Callback::Rust(Rc::new(move |cx, _| {
            let ed = cx.editor();
            if crate::view::ops::visibly_showing(ed, buf)
                && let Some(rows) = ed.buffers.get(buf).and_then(|b| b.ext.get::<Rows>())
            {
                let now = SystemTime::now();
                let lines: Vec<_> = rows
                    .0
                    .values()
                    .map(|(key, info)| (*key, line(info, &owner_name(ed, &info.owner), now)))
                    .collect();
                for (key, text) in lines {
                    crate::list::update_row(cx, buf, key, text.trim_end_matches('\n'))?;
                }
            }
            Ok(crate::Value::Nil)
        }));
        w.timer = Some(ed.timers.add(due, Some(Duration::from_secs(1)), tick));
    } else if !live && let Some(timer) = w.timer.take() {
        ed.timers.cancel(timer);
    }
}

fn jobs_buffer(cx: &mut Cx<'_>) -> Result<BufferId, CmdError> {
    let ed = cx.editor();
    if let Some(b) = list_id(ed) {
        return Ok(b);
    }
    let b = ed.create_singleton(BufferSpec {
        history: HistoryPolicy::None,
        ..BufferSpec::new(JOBS_BUFFER, BufferKind::Special).tool(JOBS_KIND)
    });
    let previous = ed.ext.insert(WatchedJobs {
        buffer: Some(b),
        ..Default::default()
    });
    if let Some(timer) = previous.and_then(|w| w.timer) {
        ed.timers.cancel(timer);
    }
    if let Some(buffer) = ed.buffers.get_mut(b) {
        buffer.ext.insert(JobsProvider);
        buffer.provider = Some(Rc::new(JobsProvider));
    }
    if let Some(list) = crate::mode::named(ed, "list") {
        activate::set_major(cx, b, list)?;
    }
    Ok(b)
}

fn list(cx: &mut Cx<'_>, _inv: &Invocation, _args: &Args) -> CmdResult {
    let b = jobs_buffer(cx)?;
    let params = DisplayParams {
        select: true,
        ..DisplayParams::PLAIN
    };
    let view = display_buffer(cx, b, DisplayAction::Other, params)
        .ok_or_else(|| CmdError::user("No window to show the job list in"))?;
    refresh_visible(cx);
    if let Some(v) = cx.editor().views.get_mut(view) {
        v.sels = SelectionSet::new(TITLES.len());
    }
    Ok(())
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    crate::session::restore::register_singleton(reg, JOBS_KIND);
    reg.background("jobs.refresh", refresh_visible);
    crate::keymap::map::define_predicate(
        reg,
        "jobs.browsing",
        crate::keymap::map::Predicate::Key(|ctx| list_id(ctx.editor()) == Some(ctx.buffer())),
    )?;
    reg.on(crate::event::bus::Subscription {
        id: Default::default(),
        kind: crate::event::EventKind::BufferRenamed,
        priority: 0,
        scope: crate::event::bus::Scope::Global,
        once: false,
        is_async: false,
        owner: reg.unit(),
        callback: crate::Callback::Rust(Rc::new(owner_renamed)),
    });
    reg.command(CommandDef::anywhere(
        "jobs.list",
        "List the processes ned runs: compilations, terminals, git, language servers.",
        Handler::Sync(list),
    ))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jobs_observer_detaches_on_the_last_visible_tab_and_returns() {
        use crate::server::tests::TestCore;
        use crate::view::tab;
        let t = TestCore::new();
        tokio::task::LocalSet::new().block_on(&t.rt, async {
            t.update(|cx| {
                let jobs = jobs_buffer(cx).expect("jobs");
                let ed = cx.editor();
                let frame = ed.focused_frame().expect("frame");
                let view = ed.focused_view(frame).expect("view");
                let scratch = ed.views[view].buffer;
                ed.show_buffer(view, jobs);
                refresh_visible(cx);
                let attached = |ed: &Editor| ed.ext.get::<WatchedJobs>().expect("watch").observer.is_some();
                assert!(attached(cx.editor()));
                tab::new_tab(cx.editor(), frame, None, scratch).expect("another tab");
                refresh_visible(cx);
                assert!(!attached(cx.editor()));
                let _ = tab::select_tab(cx.editor(), frame, 0);
                refresh_visible(cx);
                assert!(attached(cx.editor()));
                cx.editor().kill_buffer(jobs);
                let reopened = jobs_buffer(cx).unwrap();
                assert_ne!(reopened, jobs);
                assert!(!attached(cx.editor()));
                cx.editor().show_buffer(view, reopened);
                refresh_visible(cx);
                assert!(attached(cx.editor()));
            });
        });
    }
}
