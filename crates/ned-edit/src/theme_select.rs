// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Choosing a theme with `theme.select` and loading the user's theme files.
//! Invalid or unreadable files keep their last good definitions.

use std::collections::HashSet;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, InvocationId, PromptId, UnitId, ViewId};
use ned_core::command::{
    ArgSpec, ArgValue, Args, Choice, CmdError, CmdResult, CommandDef, Handler, Invocation, SourceSpec,
    StaticPlace,
};
use ned_core::cx::{AsyncCx, Cx};
use ned_core::editor::{Editor, StartupInfo};
use ned_core::event::kinds::EventKind;
use ned_core::face::check::{self, Report};
use ned_core::face::theme::{self, ThemeKind, UI_THEME};
use ned_core::face::{self, ThemeOrigin};
use ned_core::option::opt;
use ned_core::prompt::annotation::Field;
use ned_core::prompt::{Asker, ask_with_default, buffer};
use ned_core::registry::{OwnerClass, RegisterError, Registrar};
use ned_core::runtime::TaskScope;
use ned_core::unit;
use ned_core::value::Value;
use ned_platform::watch::{Depth, FsSink, WatchSpec, WatchSub};

pub const SELECT: &str = "theme.select";

pub const PREVIEW: &str = "theme.preview";

/// Wait for a quiet interval after the last change, up to `WATCH_LATENCY`.
const WATCH_DEBOUNCE: Duration = Duration::from_millis(100);

/// Maximum delay since the first change.
const WATCH_LATENCY: Duration = Duration::from_millis(500);

#[derive(Debug, Default)]
struct ThemeFile {
    digest: Option<u64>,
    defined: Option<(UnitId, Arc<str>)>,
    /// The file's startup unit ([`adopt`]), rolled back when replaced or when the file is deleted.
    adopted: Option<UnitId>,
    refused: Option<Arc<str>>,
    unreadable: Option<String>,
}

#[derive(Debug)]
struct Preview {
    picker: InvocationId,
    name: Arc<str>,
    configured: Arc<str>,
}

#[derive(Debug, Default)]
struct Themes {
    files: Vec<(PathBuf, ThemeFile)>,
    watch: Option<WatchSub>,
    reads: u64,
    /// Discard slower directory reads once a newer read or save has taken effect.
    applied: u64,
    listing_error: Option<String>,
    picking: HashSet<InvocationId>,
    /// The last picker to preview owns the binding across all frames.
    previews: Vec<Preview>,
}

impl Themes {
    fn entry(&mut self, path: &Path) -> &mut ThemeFile {
        let at = match self.files.iter().position(|(p, _)| p == path) {
            Some(at) => at,
            None => {
                self.files.push((path.to_path_buf(), ThemeFile::default()));
                self.files.len() - 1
            }
        };
        &mut self.files[at].1
    }
}

type FileRead = (PathBuf, Result<String, String>);

fn themes(ed: &mut Editor) -> &mut Themes {
    ed.ext.get_or_default::<Themes>()
}

fn user_dir(ed: &Editor) -> Option<PathBuf> {
    if ed.ext.get::<StartupInfo>().is_some_and(|info| !info.user_code()) {
        return None;
    }
    check::user_dir(ed)
}

fn digest(text: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

/// Retry while definitions succeed because each may supply a missing parent.
fn apply_all(cx: &mut Cx<'_>, files: Vec<FileRead>) {
    let mut refused: Vec<(PathBuf, Report)> = Vec::new();
    let mut defined = false;
    for (path, read) in files {
        let text = match read {
            Ok(text) => text,
            Err(why) => {
                unreadable(cx, &path, why);
                continue;
            }
        };
        match apply(cx, &path, text) {
            Some(Ok(())) => defined = true,
            Some(Err(report)) => refused.push((path, report)),
            None => {}
        }
    }
    while defined {
        defined = retry_refused(cx, &mut refused);
    }
    for (_, report) in refused {
        say(cx.editor(), &report);
    }
}

/// `None` means the text is unchanged since the last read.
fn apply(cx: &mut Cx<'_>, path: &Path, text: String) -> Option<Result<(), Report>> {
    let digest = digest(&text);
    let entry = themes(cx.editor()).entry(path);
    entry.unreadable = None;
    if entry.digest == Some(digest) {
        return None;
    }
    entry.digest = Some(digest);
    Some(check_and_define(cx, path, Arc::from(text)))
}

/// Retry earlier failures too, but only report errors for newly changed files.
fn retry_refused(cx: &mut Cx<'_>, reports: &mut Vec<(PathBuf, Report)>) -> bool {
    let pending: Vec<(PathBuf, Arc<str>)> = themes(cx.editor())
        .files
        .iter()
        .filter_map(|(path, a)| Some((path.clone(), Arc::clone(a.refused.as_ref()?))))
        .collect();
    let mut defined = false;
    for (path, text) in pending {
        let outcome = check_and_define(cx, &path, text);
        let report_index = reports.iter().position(|(p, _)| *p == path);
        match (outcome, report_index) {
            (Ok(()), Some(at)) => {
                reports.remove(at);
                defined = true;
            }
            (Ok(()), None) => defined = true,
            (Err(report), Some(at)) => reports[at].1 = report,
            (Err(_), None) => {}
        }
    }
    defined
}

fn check_and_define(cx: &mut Cx<'_>, path: &Path, text: Arc<str>) -> Result<(), Report> {
    let shown = check::shown_file(cx.editor(), path);
    let report = check::check(cx.editor(), &text, &shown);
    let previous = themes(cx.editor()).entry(path).defined.clone();
    let defined = report.passes().then(|| define(cx, &text, &shown)).flatten();
    let entry = themes(cx.editor()).entry(path);
    let Some(defined) = defined else {
        entry.refused = Some(text);
        return Err(report);
    };
    let unit = defined.0;
    entry.refused = None;
    entry.defined = Some(defined);
    let adopted = entry.adopted.take();
    for previous in previous.map(|(p, _)| p).into_iter().chain(adopted) {
        if previous != unit {
            unit::rollback(cx, previous);
        }
    }
    Ok(())
}

fn unreadable(cx: &mut Cx<'_>, path: &Path, why: String) {
    let shown = check::shown_file(cx.editor(), path);
    let entry = themes(cx.editor()).entry(path);
    if entry.unreadable.as_ref() == Some(&why) {
        return;
    }
    let line = format!("{shown}: error: {why}");
    entry.unreadable = Some(why);
    cx.editor().messages.push(line);
}

fn define(cx: &mut Cx<'_>, text: &str, shown: &str) -> Option<(UnitId, Arc<str>)> {
    let def = theme::parse(text, shown).ok()?;
    let name = Arc::clone(&def.name);
    let ed = cx.editor();
    let unit = ed.units.open(shown);
    face::define_theme(&mut Registrar::new(ed, unit, OwnerClass::User), def);
    Some((unit, name))
}

fn say(ed: &mut Editor, report: &Report) {
    for line in report.lines() {
        ed.messages.push(line);
    }
}

fn forget(cx: &mut Cx<'_>, path: &Path) {
    let state = themes(cx.editor());
    let Some(at) = state.files.iter().position(|(p, _)| p == path) else {
        return;
    };
    let (_, applied) = state.files.remove(at);
    for unit in applied
        .defined
        .map(|(unit, _)| unit)
        .into_iter()
        .chain(applied.adopted)
    {
        unit::rollback(cx, unit);
    }
}

/// Track the startup unit so reloading or deleting the file removes the old definition.
pub fn adopt(cx: &mut Cx<'_>, path: &Path, unit: UnitId) {
    if !cx.editor().units.is_open(unit) {
        return;
    }
    let entry = themes(cx.editor()).entry(path);
    if let Some(stale) = entry.adopted.replace(unit).filter(|stale| *stale != unit) {
        unit::rollback(cx, stale);
    }
}

fn adopt_startup_units(cx: &mut Cx<'_>, dir: &Path) {
    let named: Vec<(UnitId, PathBuf)> = cx
        .editor()
        .units
        .iter()
        .filter_map(|(id, unit)| {
            let file = unit.name.strip_prefix("themes/")?;
            let theme_file = !file.contains('/') && Path::new(file).extension().is_some_and(|x| x == "toml");
            theme_file.then(|| (id, dir.join(file)))
        })
        .collect();
    for (unit, path) in named {
        adopt(cx, &path, unit);
    }
}

/// A failed directory listing must leave the previous themes intact.
async fn read_dir(core: &AsyncCx, dir: &Path) -> std::io::Result<Vec<FileRead>> {
    let vfs = Arc::clone(&core.services().vfs);
    let entries = vfs.list_dir(dir).await?;
    let mut files = Vec::new();
    for entry in entries {
        let path = dir.join(&entry.name);
        if path.extension().is_none_or(|x| x != "toml") {
            continue;
        }
        let text = match vfs.read(&path).await {
            Ok(bytes) => String::from_utf8(bytes.to_vec()).map_err(|_| "not UTF-8".to_owned()),
            Err(err) => Err(format!("cannot read it: {err}")),
        };
        files.push((path, text));
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(files)
}

async fn refresh(core: &AsyncCx) -> Result<(), CmdError> {
    let started = core.update(|cx| {
        let dir = user_dir(cx.editor())?;
        let state = themes(cx.editor());
        state.reads += 1;
        Some((dir, state.reads))
    })?;
    let Some((dir, read)) = started else {
        return Ok(());
    };
    let files = read_dir(core, &dir).await;
    core.update(|cx| {
        let state = themes(cx.editor());
        if read < state.applied {
            return;
        }
        state.applied = read;
        let files = match files {
            Ok(files) => {
                state.listing_error = None;
                files
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound && state.files.is_empty() => return,
            Err(err) => {
                let message = format!("Cannot refresh themes in {}: {err}", dir.display());
                if state.listing_error.as_ref() != Some(&message) {
                    state.listing_error = Some(message.clone());
                    cx.editor().message(message);
                }
                return;
            }
        };
        let gone: Vec<PathBuf> = state
            .files
            .iter()
            .map(|(p, _)| p.clone())
            .filter(|p| !files.iter().any(|(f, _)| f == p))
            .collect();
        for path in gone {
            forget(cx, &path);
        }
        apply_all(cx, files);
    })?;
    Ok(())
}

fn spawn_refresh(cx: &mut Cx<'_>) {
    cx.spawn(
        TaskScope::Detached,
        "theme files",
        |core| -> LocalBoxFuture<'static, ()> {
            Box::pin(async move {
                // Refresh reports file errors itself.
                let _ = refresh(&core).await;
            })
        },
    );
}

/// The watch waits for a missing directory to appear.
fn at_startup_idle(cx: &mut Cx<'_>, _args: &[Value]) -> Result<Value, CmdError> {
    let Some(dir) = user_dir(cx.editor()) else {
        return Ok(Value::Nil);
    };
    let sender = cx.services().core.clone();
    let sink: FsSink = Arc::new(move |_| sender.apply("theme files", spawn_refresh));
    let spec = WatchSpec {
        root: dir,
        depth: Depth::Dir,
        filter: Some(Arc::new(|path: &Path| {
            path.extension().is_some_and(|x| x == "toml")
        })),
        debounce: WATCH_DEBOUNCE,
        max_latency: WATCH_LATENCY,
    };
    adopt_startup_units(cx, &spec.root);
    let watch = cx.services().watch.subscribe(spec, sink);
    themes(cx.editor()).watch = Some(watch);
    spawn_refresh(cx);
    Ok(Value::Nil)
}

fn at_save(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let Some(buffer) = args.first().and_then(Value::as_buffer) else {
        return Ok(Value::Nil);
    };
    let ed = cx.editor();
    let Some(dir) = user_dir(ed) else {
        return Ok(Value::Nil);
    };
    let Some(b) = ed.buffers.get(buffer) else {
        return Ok(Value::Nil);
    };
    let Some(path) = b.file.as_ref().map(|f| f.path.clone()) else {
        return Ok(Value::Nil);
    };
    if path.parent() != Some(dir.as_path()) || path.extension().is_none_or(|x| x != "toml") {
        return Ok(Value::Nil);
    }
    let text = b.text().slice(0..b.text().len()).to_string();
    // The save is the newest read: a read of the directory started before it would apply the older text.
    let state = themes(cx.editor());
    state.reads += 1;
    state.applied = state.reads;
    apply_all(cx, vec![(path, Ok(text))]);
    Ok(Value::Nil)
}

/// Match by unit because several files can define the same theme name.
fn origin_text(ed: &mut Editor, name: &str, origin: ThemeOrigin) -> String {
    let unit = face::theme_unit(ed, name);
    let file = themes(ed)
        .files
        .iter()
        .find(|(_, a)| {
            a.defined
                .as_ref()
                .is_some_and(|(by, defined)| &**defined == name && Some(*by) == unit)
        })
        .map(|(path, _)| path.clone());
    let ed: &Editor = ed;
    match (origin, file) {
        (ThemeOrigin::Defined, Some(path)) => check::shown_file(ed, &path),
        (ThemeOrigin::Defined, None) => "defined".to_owned(),
        (ThemeOrigin::Builtin, _) if name == theme::DEFAULT_THEME => "the default".to_owned(),
        (ThemeOrigin::Builtin, _) => "bundled".to_owned(),
    }
}

fn choices(ed: &mut Editor) -> Vec<Choice> {
    face::theme_names(ed)
        .into_iter()
        .filter_map(|name| {
            let (origin, kind) = face::theme_origin(ed, &name)?;
            let kind = match kind {
                ThemeKind::Dark => "dark",
                ThemeKind::Light => "light",
            };
            let fields = [
                Field::value(kind, 5),
                Field::value(origin_text(ed, &name, origin), 0),
            ];
            Some(Choice::new(name, fields))
        })
        .collect()
}

/// A preview can override the binding even when `ui.theme` already has the chosen value.
async fn choose(core: &AsyncCx, name: &str) -> CmdResult {
    let option = core
        .read(|r| r.editor().reg.options.id(UI_THEME.name))?
        .ok_or_else(|| CmdError::user("No option ui.theme"))?;
    crate::settings::set(core, option, Value::from(name)).await?;
    core.update(|cx| {
        let ed = cx.editor();
        bind(ed, name)?;
        themes(ed).previews.clear();
        Ok(())
    })?
}

fn bind(ed: &mut Editor, name: &str) -> CmdResult {
    if face::current_theme(ed).as_deref() != Some(name) {
        face::switch_theme(ed, name).map_err(|err| CmdError::user(err.to_string()))?;
    }
    Ok(())
}

/// A setter can replace the binding while one or more pickers are open.
fn preview_for(ed: &mut Editor, picker: InvocationId, name: Option<&str>) -> CmdResult {
    let configured = opt(ed, UI_THEME, BufferId::default(), ViewId::default());
    let bound = face::current_theme(ed);
    let previews = &mut themes(ed).previews;
    if previews
        .last()
        .is_some_and(|p| p.configured != configured || Some(&p.name) != bound.as_ref())
    {
        previews.clear();
    }
    if let Some(name) = name {
        bind(ed, name)?;
        let previews = &mut themes(ed).previews;
        previews.retain(|p| p.picker != picker);
        previews.push(Preview {
            picker,
            name: Arc::from(name),
            configured,
        });
    } else {
        let owns = previews.last().is_some_and(|p| p.picker == picker);
        previews.retain(|p| p.picker != picker);
        if owns {
            let restore = previews.last().map_or(configured, |p| Arc::clone(&p.name));
            bind(ed, &restore)?;
        }
    }
    Ok(())
}

fn select(core: AsyncCx, inv: Invocation, args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let activity = ned_core::redisplay::modeline::RunningActivity::begin(
            &core,
            "themes",
            "Reading themes".to_owned(),
        )?;
        activity.wait(&inv, refresh(&core)).await??;
        drop(activity);
        if let Some(ArgValue::Text(name) | ArgValue::Value(Value::Str(name))) = args.get(0) {
            return choose(&core, name).await;
        }
        let (choices, bound) = core.update(|cx| {
            let ed = cx.editor();
            face::realizer(ed);
            let bound = face::current_theme(ed).unwrap_or_else(|| Arc::from(theme::DEFAULT_THEME));
            themes(ed).picking.insert(inv.id);
            (choices(ed), bound)
        })?;
        let spec = ArgSpec::Choose {
            prompt: Arc::from("Theme: "),
            source: SourceSpec::Live {
                choices: Arc::from(choices),
                preview: preview_choice,
            },
        };
        let answer = ask_with_default(&core, Asker::of(&inv), &spec, &bound).await;
        core.update(|cx| {
            let ed = cx.editor();
            themes(ed).picking.remove(&inv.id);
            if let Err(err) = preview_for(ed, inv.id, None) {
                ed.messages.push(format!("[ned][warning] {err}"));
            }
        })?;
        match answer? {
            ArgValue::Text(name) if !name.is_empty() => choose(&core, &name).await,
            _ => choose(&core, &bound).await,
        }
    })
}

fn preview(cx: &mut Cx<'_>, inv: &Invocation, args: &Args) -> CmdResult {
    let name = match args.get(0) {
        Some(ArgValue::Text(name) | ArgValue::Value(Value::Str(name))) => name,
        _ => return Err(CmdError::user("No theme to preview")),
    };
    let prompt = buffer::innermost(cx.editor(), inv.frame).ok_or_else(no_picker)?;
    preview_choice(cx, prompt, Some(name))
}

fn no_picker() -> CmdError {
    CmdError::user("No theme picker is open (theme.select)")
}

fn preview_choice(cx: &mut Cx<'_>, prompt: PromptId, name: Option<&str>) -> CmdResult {
    let ed = cx.editor();
    let picker = buffer::asker_inv(ed, prompt)
        .filter(|id| themes(ed).picking.contains(id))
        .ok_or_else(no_picker)?;
    preview_for(ed, picker, name)
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.extension(theme::RefreshThemes(|core| Box::pin(refresh(core))));
    reg.command(CommandDef::anywhere(
        SELECT,
        "Choose a theme: the bundled ones, yours in `themes/` of the \
         configuration directory and those `ned.theme.define` made, the bound one first. `\\[settings.save]` saves the theme; in the picker \
         `\\<prompt>\\[prompt.submit]` sets `ui.theme` for this session and `\\[prompt.abort]` keeps the theme you had.",
        Handler::Async(select),
    ))?;
    reg.command(CommandDef::at(
        StaticPlace::Internal,
        PREVIEW,
        "In `theme.select`'s picker: shows the theme named without choosing it, the picker's preview of \
         the current theme; `\\<prompt>\\[prompt.submit]` chooses one, `\\[prompt.abort]` puts back the theme you had.",
        Handler::Sync(preview),
    ))?;
    let unit = reg.unit();
    reg.on(crate::global_subscription(
        unit,
        EventKind::StartupIdle,
        true,
        at_startup_idle,
    ));
    reg.on(crate::global_subscription(
        unit,
        EventKind::BufferSaved,
        false,
        at_save,
    ));
    Ok(())
}
