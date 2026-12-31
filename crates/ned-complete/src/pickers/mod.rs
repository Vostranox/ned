// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Search pickers must rebuild from [`PickerContext::dir`] for pivots and `list.refresh`.
//! Pin commands live here because `ned-edit` does not link the store.

pub mod buffers;
pub mod dirs;
mod distros;
pub mod encodings;
pub mod external;
pub mod fd;
pub mod files;
mod fonts;
pub mod help;
pub(crate) mod hosts;
pub mod kill_ring;
pub mod lines;
pub mod locate;
pub mod marks;
pub mod mx;
pub mod outline;
pub mod pins;
pub mod process;
pub mod projects;
pub mod prompt;
pub mod recent;
pub mod references;
pub mod rg;
pub mod spaces;
pub mod symbols;
pub mod tabs;
pub mod visit;
pub mod zoxide;

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::{SubId, ViewId};
use ned_core::command::{Args, CmdResult, CommandDef, Handler, Initial, Invocation, StaticPlace, look_up};
use ned_core::event::bus::Subscription;
use ned_core::event::kinds::EventKind;
pub(crate) use ned_core::files::visit::{abbreviate, abbreviate_dir};
use ned_core::project::root::normalize;
use ned_core::prompt::Asker;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::value::{Callback, Value};
use ned_core::{AsyncCx, CmdError, Cx, Editor};

use crate::input;
use crate::session::{Choice, PickerContext, pick_named};

type OnEvent = fn(&mut Cx<'_>, &[Value]) -> Result<Value, CmdError>;

pub(super) fn subscribe(reg: &mut Registrar<'_>, kind: EventKind, callback: OnEvent) {
    let owner = reg.unit();
    reg.on(Subscription {
        id: SubId::default(),
        kind,
        priority: 0,
        scope: ned_core::event::bus::Scope::Global,
        once: false,
        is_async: false,
        callback: Callback::Rust(Rc::new(callback)),
        owner,
    });
}

const LABEL_COMPONENT: usize = 20;

/// Candidates per push into a session's stream. The core applies a bounded batch per step.
pub(crate) const CHUNK: usize = 1000;

struct Scope {
    view: ViewId,
    picker: &'static str,
    at: Where,
}

/// Pivots and refreshed exports pass multiple roots to the next build for this window and picker.
#[derive(Default)]
struct Scopes(Vec<Scope>);

/// The directory the command chose and whether a universal prefix requested ignored project files
/// or additional buffer switcher sources.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Where {
    pub(crate) dir: PathBuf,
    pub(crate) wide: bool,
}

/// The spinner is shared across frames until the last operation finishes or drops.
pub(crate) async fn working<T>(
    core: &AsyncCx,
    inv: &Invocation,
    activity: (&'static str, &str),
    label: &str,
    work: impl Future<Output = Result<T, CmdError>>,
) -> Result<T, CmdError> {
    let _activity = ned_core::redisplay::modeline::running(core, activity.0, activity.1)?;
    let message = core.update(|cx| {
        let ed = cx.editor();
        let cancel = ned_core::keymap::describe::KeyNames::here(ed).key("keyboard.quit_dwim");
        let message = format!("{label}…  {cancel} to cancel");
        ned_core::prompt::echo::flash(ed, inv.frame, &message);
        message
    })?;
    let result = work.await;
    core.update(|cx| {
        if let Some(frame) = cx.editor().frames.get_mut(inv.frame)
            && frame.echo.message.as_deref() == Some(message.as_str())
        {
            frame.echo.message = None;
        }
    })?;
    result
}

/// `pick_named` must build immediately so another build cannot take this scope.
pub(crate) async fn pick_in(
    core: &AsyncCx,
    asker: Asker,
    name: &'static str,
    at: Where,
) -> Result<Choice, CmdError> {
    let view = asker.origin;
    core.update(|cx| {
        cx.editor().ext.get_or_default::<Scopes>().0.push(Scope {
            view,
            picker: name,
            at,
        });
    })?;
    let choice = pick_named(core, asker, name).await;
    // A picker that failed before its build took the scope leaves it behind.
    let _ = core.update(|cx| take_scope(cx.editor(), view, name));
    choice
}

pub(crate) fn scope(ed: &mut Editor, ctx: &PickerContext, name: &str) -> Where {
    chosen_scope(ed, ctx, name).unwrap_or_else(|| Where {
        dir: ctx.dir.clone(),
        wide: false,
    })
}

/// A picker opened by name or rebuilt by a pivot or `list.refresh` has no command scope.
pub(crate) fn chosen_scope(ed: &mut Editor, ctx: &PickerContext, name: &str) -> Option<Where> {
    take_scope(ed, ctx.view, name)
}

fn take_scope(ed: &mut Editor, view: ViewId, name: &str) -> Option<Where> {
    let scopes = &mut ed.ext.get_mut::<Scopes>()?.0;
    let at = scopes.iter().position(|s| s.view == view && s.picker == name)?;
    Some(scopes.remove(at).at)
}

pub(crate) fn buffer_dir(core: &AsyncCx, inv: &Invocation) -> Result<PathBuf, CmdError> {
    Ok(core.read(|r| inv.directory(r.editor()))?.unwrap_or_default())
}

pub(crate) async fn project_or(core: &AsyncCx, dir: &Path) -> Result<PathBuf, CmdError> {
    Ok(ned_core::project::root::find_root(core, dir)
        .await?
        .map_or_else(|| dir.to_path_buf(), |root| root.dir))
}

/// Keep input typed during the root lookup for the returned [`Asker`].
pub(crate) async fn project_root(core: &AsyncCx, inv: &Invocation) -> Result<(PathBuf, Asker), CmdError> {
    let here = buffer_dir(core, inv)?;
    look_up(core, inv, project_or(core, &here)).await
}

pub(crate) fn dir_label(ed: &Editor, dir: &Path) -> String {
    let dir = normalize(dir);
    if let Some(Some(root)) = ned_core::project::root::cached_root(ed, &dir)
        && root.dir == dir
    {
        return format!("Project {}", root.name);
    }
    left_truncate(&abbreviate(&dir))
}

pub(crate) fn search_label(ed: &Editor, tool: &str, dirs: &[PathBuf]) -> String {
    let named: Vec<String> = dirs.iter().map(|dir| dir_label(ed, dir)).collect();
    format!("{tool} ({}): ", named.join(", "))
}

#[derive(Default)]
struct Several(Vec<(ViewId, Arc<str>, Vec<PathBuf>)>);

pub(crate) fn search_several(ed: &mut Editor, view: ViewId, name: &str, dirs: Vec<PathBuf>) {
    let several = &mut ed.ext.get_or_default::<Several>().0;
    several.retain(|(v, n, _)| !(*v == view && **n == *name));
    several.push((view, Arc::from(name), dirs));
}

/// Clears any directories left by [`search_several`] if the build did not take them.
pub(crate) fn forget_several(ed: &mut Editor, view: ViewId, name: &str) {
    if let Some(several) = ed.ext.get_mut::<Several>() {
        several.0.retain(|(v, n, _)| !(*v == view && **n == *name));
    }
}

pub(crate) fn searched_dirs(ed: &mut Editor, ctx: &PickerContext, name: &str, dir: &Path) -> Vec<PathBuf> {
    given_dirs(ed, ctx, name).unwrap_or_else(|| vec![normalize(dir)])
}

pub(crate) fn given_dirs(ed: &mut Editor, ctx: &PickerContext, name: &str) -> Option<Vec<PathBuf>> {
    let given = ed.ext.get_mut::<Several>().and_then(|several| {
        let at = several
            .0
            .iter()
            .position(|(v, n, _)| *v == ctx.view && **n == *name)?;
        Some(several.0.remove(at).2)
    })?;
    (!given.is_empty()).then(|| given.iter().map(|d| normalize(d)).collect())
}

/// Search hits are relative to the deepest directory shared by all roots.
pub(crate) fn common_dir(dirs: &[PathBuf]) -> PathBuf {
    let Some((first, rest)) = dirs.split_first() else {
        return PathBuf::new();
    };
    let mut common = first.clone();
    for dir in rest {
        while !dir.starts_with(&common) {
            if !common.pop() {
                return PathBuf::from("/");
            }
        }
    }
    common
}

fn left_truncate(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return path.chars().take(1).collect();
    }
    let mut parts = trimmed.rsplitn(3, '/');
    let (Some(last), Some(parent), Some(_)) = (parts.next(), parts.next(), parts.next()) else {
        return trimmed.to_owned();
    };
    let cut = |s: &str| -> String {
        if s.chars().count() > LABEL_COMPONENT {
            let kept: String = s.chars().take(LABEL_COMPONENT - 1).collect();
            format!("{kept}…")
        } else {
            s.to_owned()
        }
    };
    let truncated = format!("…/{}/{}", cut(parent), cut(last));
    if truncated.chars().count() < trimmed.chars().count() {
        truncated
    } else {
        trimmed.to_owned()
    }
}

pub(crate) fn region_seed(ed: &Editor, ctx: &PickerContext) -> Initial {
    let active = ed.views.get(ctx.view).is_some_and(|v| v.sels.region.is_active());
    match &ctx.seed {
        Some(region) if active && !region.is_empty() => {
            Initial::Text(Arc::from(input::seed_for(region, input::regex_syntax(ed))))
        }
        _ => Initial::Empty,
    }
}

pub(crate) fn option_value<'a>(
    word: &'a str,
    short: &str,
    long: &str,
    rest: &mut impl Iterator<Item = &'a str>,
) -> Option<&'a str> {
    if word == short || word == long {
        return rest.next();
    }
    word.strip_prefix(long)
        .and_then(|v| v.strip_prefix('='))
        .or_else(|| word.strip_prefix(short).filter(|v| !v.is_empty()))
}

pub(crate) type AsyncRun = fn(AsyncCx, Invocation, Args) -> LocalBoxFuture<'static, CmdResult>;

pub(crate) fn command(
    reg: &mut Registrar<'_>,
    name: &str,
    doc: &str,
    run: AsyncRun,
) -> Result<(), RegisterError> {
    command_in(reg, StaticPlace::Anywhere, name, doc, run)
}

pub(crate) fn command_in(
    reg: &mut Registrar<'_>,
    place: StaticPlace,
    name: &str,
    doc: &str,
    run: AsyncRun,
) -> Result<(), RegisterError> {
    reg.command(CommandDef::at(place, name, doc, Handler::Async(run)))
        .map(drop)
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    fonts::install(reg)?;
    prompt::install(reg)?;
    pins::install(reg)?;
    external::install(reg)
}
