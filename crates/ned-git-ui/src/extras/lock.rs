// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! `sections::find_view` skips locked buffers so they keep showing the same value.

use ned_base::{BufferId, ModeId};
use ned_core::command::Args;
use ned_core::list::index::Visit;
use ned_core::menu;
use ned_core::{CmdError, CmdResult, Cx, Editor, Invocation};
use ned_git::diff_model::DiffSource;

use crate::diff_buffer::DIFF_MODE;
use crate::log::{FILE_LOG_MODE, LOG_MODE, LOG_REFRESH_MENU, REFLOG_MODE};
use crate::revision::REVISION_MODE;
use crate::sections;
use crate::{revision, stash};

pub struct BufferLock {
    pub unlocked_name: String,
    pub value: String,
}

const LOCKABLE: [&str; 6] = [
    DIFF_MODE,
    LOG_MODE,
    FILE_LOG_MODE,
    REFLOG_MODE,
    REVISION_MODE,
    stash::STASH_MODE,
];

pub(super) fn lockable(ed: &Editor, mode: ModeId) -> bool {
    lock_mode(ed, mode).is_some()
}

fn lock_mode(ed: &Editor, mode: ModeId) -> Option<&'static str> {
    LOCKABLE
        .into_iter()
        .find(|name| ned_core::mode::named(ed, name) == Some(mode))
}

pub fn locked_name(name: &str, value: &str) -> String {
    match name.split_once(": ") {
        Some((kind, repo)) => format!("{kind}({value}): {repo}"),
        None => format!("{name}({value})"),
    }
}

/// Display options do not distinguish locks on the same diff.
pub(super) fn diff_value(source: &DiffSource) -> Option<String> {
    let DiffSource::Query { args, .. } = source else {
        return None;
    };
    let commit = args.first().is_some_and(|arg| arg == "show");
    let mut words: Vec<String> = Vec::new();
    let mut files = false;
    for arg in args.iter().skip(1).map(|a| a.to_string_lossy()) {
        if arg == "--" {
            files = true;
            words.push(arg.into_owned());
        } else if commit && !files && !arg.starts_with('-') {
            // Keep the commit's range distinct from the work tree against that commit.
            words.push(format!("{arg}^..{arg}"));
        } else if files || !arg.starts_with('-') || matches!(&*arg, "--cached" | "--no-index") {
            words.push(arg.into_owned());
        }
    }
    if words.last().map(String::as_str) == Some("--") {
        words.pop();
    }
    (!words.is_empty()).then(|| words.join(" "))
}

fn lock_value(ed: &Editor, b: BufferId) -> String {
    if let Some(rev) = revision::requested_rev(ed, b) {
        return rev.rev.to_string();
    }
    if let Some(log) = crate::log::lock_value(ed, b) {
        return log;
    }
    let Some(buffer) = ed.buffers.get(b) else {
        return String::new();
    };
    let source = crate::diff_buffer::shown_model(ed, b);
    if let Some(value) = source.and_then(|model| diff_value(model.source())) {
        return value;
    }
    let text = buffer.text();
    text.slice(text.line_range(0))
        .to_cow()
        .trim()
        .chars()
        .take(60)
        .collect()
}

impl BufferLock {
    pub(crate) fn refresh(ed: &mut Editor, b: BufferId, name: Option<String>) {
        if ed.buffers.get(b).and_then(|buf| buf.ext.get::<Self>()).is_none() {
            if let Some(name) = name {
                ed.buffers.rename(b, &name);
            }
            return;
        }
        ed.flush(b);
        let value = lock_value(ed, b);
        if let Some(lock) = ed.buffers.get_mut(b).and_then(|buf| buf.ext.get_mut::<Self>())
            && (lock.value != value || name.is_some())
        {
            if let Some(name) = name {
                lock.unlocked_name = name;
            }
            lock.value = value;
            let name = locked_name(&lock.unlocked_name, &lock.value);
            ed.buffers.rename(b, &name);
        }
    }
}

/// Keep only one unlocked buffer per mode and repository. Unlocking can kill this buffer.
pub(super) fn toggle_buffer_lock(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    crate::log::close_unchanged_refresh(cx);
    let (b, _) = ned_core::list::grammar::point(cx, inv).ok_or_else(|| CmdError::user("No buffer"))?;
    let showing = toggle(cx, b)?;
    if showing == b {
        crate::log::apply_view_args(cx.editor(), inv, b);
    } else if menu::top(cx.editor()).is_some_and(|m| &*m.spec.name == LOG_REFRESH_MENU) {
        menu::close_all(cx);
    }
    crate::diff_buffer::apply_pending(cx, inv, showing);
    if showing != b {
        cx.editor().kill_buffer(b);
    }
    Ok(())
}

fn toggle(cx: &mut Cx<'_>, b: BufferId) -> Result<BufferId, CmdError> {
    let ed = cx.editor();
    let repo = sections::ui_buffer(ed, b)
        .map(|m| m.repo().clone())
        .ok_or_else(|| CmdError::user("Not a git buffer"))?;
    let buffer = ed.buffers.get(b).ok_or_else(|| CmdError::user("No buffer"))?;
    let mode = buffer.major;
    let Some(mode_name) = lock_mode(ed, mode) else {
        return Err(CmdError::user("Buffer has no value it could be locked to"));
    };
    let name = buffer.name().to_string();
    if let Some(lock) = buffer.ext.get::<BufferLock>() {
        let unlocked_name = lock.unlocked_name.clone();
        if let Some(other) = sections::find_view(ed, &repo, mode_name) {
            ned_core::list::target::show(cx, other, Visit::Here)?;
            return Ok(other);
        }
        let ed = cx.editor();
        if let Some(buffer) = ed.buffers.get_mut(b) {
            buffer.ext.remove::<BufferLock>();
        }
        ed.buffers.rename(b, &unlocked_name);
        return Ok(b);
    }
    let value = lock_value(ed, b);
    let locked = locked_name(&name, &value);
    let same = sections::buffers_of(ed, &repo).into_iter().find(|&o| {
        o != b
            && ed.buffers.get(o).is_some_and(|other| {
                other.major == mode
                    && other
                        .ext
                        .get::<BufferLock>()
                        .is_some_and(|lock| lock.value == value)
            })
    });
    if let Some(other) = same {
        ned_core::list::target::show(cx, other, Visit::Here)?;
        return Ok(other);
    }
    let ed = cx.editor();
    if let Some(buffer) = ed.buffers.get_mut(b) {
        buffer.ext.insert(BufferLock {
            unlocked_name: name,
            value,
        });
    }
    ed.buffers.rename(b, &locked);
    Ok(b)
}

#[test]
fn a_commit_and_the_work_tree_lock_separately_with_the_same_file_filter() {
    let lock = |query: crate::diff_buffer::Query| {
        let query = query.with_files(&["src/a.rs".into()]).with_flags(&["-w"]);
        diff_value(&DiffSource::Query {
            args: query.args,
            worktree: query.worktree,
        })
    };
    let commit = lock(crate::diff_buffer::root_query("main", "commit main"));
    let worktree = lock(crate::diff_buffer::range_query("main"));
    assert_eq!(commit.as_deref(), Some("main^..main -- src/a.rs"));
    assert_eq!(worktree.as_deref(), Some("main -- src/a.rs"));
}
