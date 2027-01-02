// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Directory history and session restore. Ordinary listings share one buffer per directory,
//! including restored placeholders. Project trees stay separate.
//! Searches and exports are left out of saved sessions.

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::BufferId;
use ned_complete::session::{Choice, EmptyInput, SessionSpec, SortOrder, pick, pick_named, picker_defined};
use ned_complete::source::fixed::StaticSource;
use ned_complete::source::{Candidate, Category};
use ned_core::command::dispatch::run_nested;
use ned_core::command::{Args, CmdResult, Invocation, InvokeOrigin, StaticPlace};
use ned_core::event::bus::{Scope, Subscription};
use ned_core::event::kinds::EventKind;
use ned_core::list::{Target, Visit};
use ned_core::prompt::Asker;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::session::recipe::{
    self as session_recipe, BufferRecipe, RestoreFuture, Restoring, Saver, recorded_file, recorded_listing,
};
use ned_core::session::{RESTORED_EVENT, restore as session_restore};
use ned_core::value::{Handle, Value};
use ned_core::{AsyncCx, Buffer, Callback, CmdError, Cx, Editor};
use serde_json::{Value as Json, json};

use crate::buffer::{self, Source, Spot};

const HISTORY_MAX: usize = 200;

const DIRS_PICKER: &str = "dirs";

#[derive(Default)]
struct History(Vec<PathBuf>);

/// Navigation can reuse the buffer, so a mode hook would miss later directory visits.
pub const VISITED_EVENT: &str = "dir.visited";

pub(crate) fn visited(cx: &mut Cx<'_>, buf: BufferId, dir: &Path) {
    let history = &mut cx.editor().ext.get_or_default::<History>().0;
    history.retain(|d| d != dir);
    history.insert(0, dir.to_path_buf());
    history.truncate(HISTORY_MAX);
    cx.emit(
        EventKind::Feature(Arc::from(VISITED_EVENT)),
        Some(buf),
        vec![
            Value::Handle(Handle::Buffer(buf)),
            Value::Str(Arc::from(dir.to_string_lossy().as_ref())),
        ],
    );
}

/// The directories of the live dir buffers, most recently visited first.
fn recent(ed: &Editor, frame: ned_base::FrameId) -> Vec<PathBuf> {
    let held = ned_core::space::filter(ed, frame);
    let live: Vec<PathBuf> = buffer::all(ed)
        .filter(|(id, d)| d.is_dir_listing() && !d.side && held.is_none_or(|set| set.contains(id)))
        .map(|(_, d)| d.root.clone())
        .collect();
    let history = ed
        .ext
        .get::<History>()
        .map(|h| h.0.as_slice())
        .unwrap_or_default();
    let mut dirs: Vec<PathBuf> = history.iter().filter(|d| live.contains(d)).cloned().collect();
    dirs.extend(live.into_iter().filter(|d| !history.contains(d)));
    dirs
}

fn history_session(ed: &Editor, inv: &Invocation) -> Result<SessionSpec, CmdError> {
    let mut dirs = recent(ed, inv.frame);
    if let Some(current) = buffer::state(ed, inv.buffer) {
        dirs.sort_by_key(|dir| *dir == current.root);
    }
    if dirs.is_empty() {
        return Err(CmdError::user("No directory history"));
    }
    let candidates = dirs
        .into_iter()
        .map(|d| Candidate::new(d.to_string_lossy().into_owned()).with_target(Target::Dir(d)))
        .collect();
    let source = Rc::new(StaticSource::new(
        "dired-history",
        Category::Directory,
        candidates,
    ));
    let mut spec = SessionSpec::new("Open directory: ", source);
    spec.sort = SortOrder::Store;
    spec.require_match = true;
    spec.empty_input = EmptyInput::First;
    Ok(spec)
}

fn chosen_dir(choice: Choice) -> Option<PathBuf> {
    match choice {
        Choice::Candidate(c) => match c.target {
            Some(Target::Dir(d)) => Some(d),
            _ => Some(PathBuf::from(&*c.text)),
        },
        Choice::Input(text) if !text.is_empty() => Some(PathBuf::from(&*text)),
        Choice::Input(_) => None,
    }
}

fn jump_dwim(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let asker = Asker::of(&inv);
        let choice = if core.read(|r| picker_defined(r.editor(), DIRS_PICKER))? {
            pick_named(&core, asker, DIRS_PICKER).await?
        } else {
            let spec = core.read(|r| history_session(r.editor(), &inv))??;
            pick(&core, asker, spec).await?
        };
        let dir = chosen_dir(choice).ok_or_else(|| CmdError::user("No directory given"))?;
        let dir = ned_core::project::root::normalize(&dir);
        core.update(|cx| buffer::open(cx, dir, Visit::Here, Spot::FirstFile).map(drop))?
    })
}

fn or_file(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let (in_dir_buffer, file, dir, find) = core.read(|r| {
            let ed = r.editor();
            let b = ed.buffers.get(inv.buffer);
            (
                buffer::state(ed, inv.buffer).is_some(),
                b.and_then(|b| b.file.as_ref()).map(|f| f.path.clone()),
                b.map(|b| b.dir.clone()).unwrap_or_default(),
                ed.reg.commands.id("file.find"),
            )
        })?;
        if in_dir_buffer {
            let find = find.ok_or_else(|| CmdError::user("file.find is not available"))?;
            return run_nested(&core, &inv, find, InvokeOrigin::Lua, None).await;
        }
        if let Some((parent, name)) = file.as_deref().and_then(|f| Some((f.parent()?, f.file_name()?))) {
            let key = Arc::from(crate::listing::key_of(name));
            return buffer::open_at_file(&core, &inv, parent.to_path_buf(), key).await;
        }
        if dir.as_os_str().is_empty() {
            return Err(CmdError::user("This buffer has no directory"));
        }
        core.update(|cx| buffer::open(cx, dir, Visit::Here, Spot::FirstFile).map(drop))?
    })
}

pub const RECIPE_KIND: &str = ned_core::buffer::kind::DIR_LISTING;

fn claims(ed: &Editor, b: &Buffer) -> bool {
    buffer::state(ed, b.id).is_some_and(|d| matches!(d.source, Source::Dir))
}

fn save(ed: &Editor, b: BufferId) -> Option<Json> {
    let d = buffer::state(ed, b).filter(|d| matches!(d.source, Source::Dir))?;
    let mut data = json!({});
    session_recipe::record_path(&mut data, "dir", &d.root);
    if d.side {
        data["side"] = json!(true);
    }
    session_recipe::save_path_title(ed.buffers.get(b)?, &mut data);
    Some(data)
}

pub(crate) fn placeholders_in(ed: &Editor, gone: impl Fn(&Path) -> bool) -> Vec<BufferId> {
    let files = session_restore::placeholders(ed, session_recipe::FILE)
        .into_iter()
        .filter(|(_, data)| recorded_file(data).is_some_and(|path| gone(&path)));
    let listings = session_restore::placeholders(ed, RECIPE_KIND)
        .into_iter()
        .filter(|(_, data)| recorded_listing(data).is_some_and(|(dir, _)| gone(&dir)));
    files.chain(listings).map(|(p, _)| p).collect()
}

pub(crate) fn stand_in(ed: &mut Editor, buf: BufferId, dir: &Path) {
    for (p, data) in session_restore::placeholders(ed, RECIPE_KIND) {
        if recorded_listing(&data).is_some_and(|(root, side)| !side && root == dir) {
            session_restore::supersede(ed, p, buf);
        }
    }
}

fn on_restored(cx: &mut Cx<'_>, _args: &[Value]) -> Result<Value, CmdError> {
    let ed = cx.editor();
    for (p, data) in session_restore::placeholders(ed, RECIPE_KIND) {
        // An earlier placeholder may already have replaced this one.
        let Some((dir, false)) = recorded_listing(&data).filter(|_| ed.buffers.get(p).is_some()) else {
            continue;
        };
        let listing = buffer::find(ed, &dir).unwrap_or(p);
        stand_in(ed, listing, &dir);
    }
    Ok(Value::Nil)
}

fn restore(core: AsyncCx, what: Restoring) -> RestoreFuture {
    Box::pin(async move {
        let (dir, side) = recorded_listing(&what.data).ok_or("no directory recorded")?;
        if !core
            .services()
            .vfs
            .stat(&dir)
            .await
            .is_ok_and(|s| s.kind == ned_platform::fs::FileKind::Dir)
        {
            return Err(format!("directory vanished: {}", dir.display()));
        }
        core.update(move |cx| match buffer::find(cx.editor(), &dir) {
            _ if side => crate::side::tree_of(cx, dir).map_err(|err| err.to_string()),
            Some(b) => Ok(b),
            None => buffer::create(cx, dir, Source::Dir).map_err(|err| err.to_string()),
        })
        .map_err(|err| err.to_string())?
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.on(Subscription {
        id: Default::default(),
        kind: EventKind::Feature(Arc::from(RESTORED_EVENT)),
        priority: 0,
        scope: Scope::Global,
        once: false,
        is_async: false,
        callback: Callback::Rust(Rc::new(on_restored)),
        owner: reg.unit(),
    });
    session_recipe::define(
        reg,
        BufferRecipe {
            kind: Arc::from(RECIPE_KIND),
            priority: 0,
            claims: Rc::new(claims),
            save: Saver::Rust(Rc::new(save)),
            restore: Rc::new(restore),
        },
    );
    buffer::define(
        reg,
        StaticPlace::Anywhere,
        &[
            (
                "dir.jump_dwim",
                "Pick a directory whose listing is still open.\n\nOn empty input, \\<picker>\\[prompt.submit_input] opens the most recent other listing.",
                jump_dwim,
            ),
            (
                "dir.or_file",
                "In a directory listing, find a file; elsewhere list the current file's directory.",
                or_file,
            ),
        ],
    )
}
