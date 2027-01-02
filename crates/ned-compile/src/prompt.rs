// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Compilation prompts must show an unconfirmed terminal command in full.
//! A program could otherwise hide part of the command beyond the visible input.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, FrameId, PromptId};
use ned_complete::session;
use ned_core::command::StaticPlace;
use ned_core::command::args::{ArgValue, Args};
use ned_core::command::dispatch::run_nested;
use ned_core::command::invocation::{Invocation, InvokeOrigin, Prefix};
use ned_core::editor::Editor;
use ned_core::event::bus::BufferKinds;
use ned_core::event::kinds::EventKind;
use ned_core::files::save::save_some;
use ned_core::files::wsl::learn_default;
use ned_core::keymap::map::define;
use ned_core::option::{OptValue, opt};
use ned_core::project::ask::{self, Use};
use ned_core::project::config;
use ned_core::project::root::{cached_root, find_root};
use ned_core::prompt::dir_pivot::{self, DirPrompt};
use ned_core::prompt::{self, Asker, SHELL_MAP, history};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::value::{Handle, Value};
use ned_core::view::buffer_dir;
use ned_core::{AsyncCx, CmdError, CmdResult, CommandDef, Cx, Handler};
use ned_platform::remote::wsl::{self, Feature};
use smallvec::smallvec;

use crate::request::{CompileRequest, Overrides};
use crate::run;

pub const COMPILE_PROMPT_MAP: &str = "prompt:compile-command";

pub const HISTORY: &str = ned_core::project::tasks::COMPILE_HISTORY;

ned_core::declare_options! {
    /// Whether a compile asks before saving each modified file buffer; otherwise it saves them all.
    pub ASK_ABOUT_SAVE: bool = "compile.ask_about_save", default true, scopes GLOBAL | PROJECT;
    /// The variables a compilation's job gets on top of its environment, also for a leading `cd`:
    /// `NAME=value` sets one, a bare `NAME` removes it. None by default, so tools colour their output
    /// (`compile.rich`); `NO_COLOR=1` asks them not to. They come after a trusted project's `[env]`
    /// (`.ned/project.toml`), so they win for a name both set.
    pub ENVIRONMENT: Vec<Arc<str>> = "compile.environment", default Vec::new(), scopes GLOBAL | PROJECT,
        example vec![Arc::from("NO_COLOR=1")];
}

/// Return the directory where the command was accepted, which may differ from `dir`.
pub(crate) async fn read_command(
    core: &AsyncCx,
    asker: Asker,
    origin: PathBuf,
    dir: PathBuf,
    initial: Option<String>,
) -> Result<(Arc<str>, PathBuf), CmdError> {
    let view = asker.origin;
    let prompt = DirPrompt {
        what: "Compile",
        history: HISTORY,
        map: COMPILE_PROMPT_MAP,
    };
    // If a trusted `project.toml` changed, the trust check comes before the prompt offers its tasks.
    let tasks_wait = core.read(|r| {
        let ed = r.editor();
        config::changed(ed, &dir).is_some()
            && config::files_of(ed, &dir).is_some_and(|f| !f.tasks().is_empty())
    })?;
    if tasks_wait {
        ask::settled(core, &dir, Use::Tasks).await?;
    }
    let latest = core.update(|cx| {
        run::latest_request(cx.editor())
            .filter(|request| may_fill_in(cx, asker.frame, request))
            .map(|request| request.command.to_string())
    })?;
    let root = dir.clone();
    let (command, dir) = dir_pivot::read(core, asker, prompt, origin, dir, move |ed| {
        initial
            .clone()
            .or_else(|| prompt::region_text(ed, view))
            .or_else(|| latest.clone())
            .or_else(|| first_task(ed, &root))
            .unwrap_or_default()
    })
    .await?;
    // The prompt added it to the history already. Compile's history keeps each command once.
    core.update(|cx| history::add_once(cx, HISTORY, &command))?;
    Ok((command, dir))
}

fn may_fill_in(cx: &mut Cx<'_>, frame: FrameId, request: &CompileRequest) -> bool {
    !request.unconfirmed || session::shows_whole(cx, frame, &request.command)
}

fn first_task(ed: &Editor, root: &Path) -> Option<String> {
    let files = config::files(ed, root)?;
    config::offered_tasks(ed, &files)
        .first()
        .map(|task| task.cmd.to_string())
}

fn offer_tasks(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let Some(Value::Handle(Handle::Buffer(b))) = args.first() else {
        return Ok(Value::Nil);
    };
    let ed = cx.editor();
    let Some(id) = ed.prompts.iter().find(|(_, p)| p.buffer == *b).map(|(id, _)| id) else {
        return Ok(Value::Nil);
    };
    if prompt::buffer::history(ed, id).as_deref() != Some(HISTORY) {
        return Ok(Value::Nil);
    }
    let future = other_tasks(ed, *b, id);
    prompt::buffer::set_history_view(ed, id, Some(history::HistoryView::each_once()), future);
    Ok(Value::Nil)
}

fn other_tasks(ed: &Editor, b: BufferId, id: PromptId) -> Rc<[Arc<str>]> {
    let Some(dir) = ed.buffers.get(b).map(|buffer| buffer.dir.clone()) else {
        return Rc::from([]);
    };
    let root = cached_root(ed, &dir).flatten().map_or(dir, |root| root.dir);
    let Some(files) = config::files(ed, &root) else {
        return Rc::from([]);
    };
    let input = prompt::buffer::input(ed, id).unwrap_or_default();
    config::offered_tasks(ed, &files)
        .iter()
        .filter(|task| *task.cmd != *input)
        .map(|task| Arc::clone(&task.cmd))
        .collect()
}

pub(crate) async fn save_buffers(core: &AsyncCx, asker: Asker) -> CmdResult {
    let ask = core.read(|r| {
        let ed = r.editor();
        let view = asker.origin;
        let buffer = ed.views.get(view).map(|v| v.buffer).unwrap_or_default();
        opt(ed, ASK_ABOUT_SAVE, buffer, view)
    })?;
    save_some(core, asker, ask).await.map(drop)
}

fn raw_prefix(inv: &Invocation) -> bool {
    matches!(inv.prefix, Prefix::Universal(_))
}

pub(crate) fn check_command(command: &str) -> CmdResult {
    if command.trim().is_empty() {
        return Err(CmdError::user("No compile command given"));
    }
    Ok(())
}

fn compile_project(core: AsyncCx, inv: Invocation, args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move { compile(&core, &inv, &args, true).await })
}

fn compile_here(core: AsyncCx, inv: Invocation, args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move { compile(&core, &inv, &args, false).await })
}

async fn compile(core: &AsyncCx, inv: &Invocation, args: &Args, project: bool) -> CmdResult {
    let overrides = Overrides::of(args);
    let origin = core.read(|r| buffer_dir(r.editor(), inv.view))?;
    let dir = match (overrides.dir, project) {
        (Some(dir), _) => dir,
        (None, true) => find_root(core, &origin)
            .await?
            .map_or_else(|| origin.clone(), |r| r.dir),
        (None, false) => origin.clone(),
    };
    let asker = Asker::of(inv);
    let (command, dir) = match overrides.command {
        Some(command) => (command, dir),
        None => {
            let input = overrides.input.as_deref().map(str::to_owned);
            read_command(core, asker.clone(), origin, dir, input).await?
        }
    };
    check_command(&command)?;
    save_buffers(core, asker.clone()).await?;
    let project = find_root(core, &dir).await?;
    if raw_prefix(inv) {
        return in_terminal(core, inv, &command, &dir).await;
    }
    let request = CompileRequest::automatic(&command, dir, project);
    run::start_reusing(core, request, Some(asker)).await.map(drop)
}

async fn in_terminal(core: &AsyncCx, inv: &Invocation, command: &str, dir: &Path) -> CmdResult {
    let id = core.read(|r| r.editor().reg.commands.id("terminal.run"))?;
    let id = id.ok_or_else(|| CmdError::user("terminal.run is not available yet"))?;
    let args = terminal_args(core, command, dir).await?;
    run_nested(core, inv, id, InvokeOrigin::Lua, Some(args)).await
}

/// Resolve the shell only after the build directory's project settings and trust decision.
pub(crate) async fn terminal_args(core: &AsyncCx, command: &str, dir: &Path) -> Result<Args, CmdError> {
    if core.read(|r| run::ready_project(r.editor(), dir).is_none())? {
        run::launch_project(core, dir).await?;
    }
    ask::settled(core, dir, Use::Process(command)).await?;
    learn_default(core, Feature::Compile, dir, command).await?;
    let (argv, env, name) = core.read(|r| {
        let ed = r.editor();
        let (argv, env) = run::terminal_options(ed, &r.services().env, dir, command);
        // `terminal.run` uses explicit names verbatim.
        let name = format!("{}/compile", ned_core::project::root::display_name(ed, dir));
        (argv, env, name)
    })?;
    let text = |s: &str| Value::Str(Arc::from(s));
    let argv: Rc<[Value]> = argv.iter().map(|arg| text(&arg.to_string_lossy())).collect();
    let table: BTreeMap<Arc<str>, Value> = [
        ("argv", Value::List(argv)),
        ("env", env.to_value()),
        (
            "cwd",
            text(&wsl::job_dir(Feature::Compile, dir).to_string_lossy()),
        ),
        ("name", text(&name)),
        ("state", text("char")),
        ("placement", text("popup")),
    ]
    .into_iter()
    .map(|(key, value)| (Arc::from(key), value))
    .collect();
    Ok(Args(smallvec![ArgValue::Value(Value::Map(Rc::new(table)))]))
}

fn recompile(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let last = core.read(|r| {
            let ed = r.editor();
            run::last_request(ed, inv.buffer).or_else(|| run::latest_request(ed))
        })?;
        let mut request = last.ok_or_else(|| CmdError::user("No compilation to repeat"))?;
        let asker = Asker::of(&inv);
        if !core.update(|cx| may_fill_in(cx, asker.frame, &request))? {
            return Err(CmdError::user(
                "Not run: the terminal's command is too long to show whole in the prompt. The first line of its \
                 output shows it; run it again in the terminal",
            ));
        }
        if raw_prefix(&inv) || request.unconfirmed {
            let origin = request.dir.clone();
            let (command, dir) = read_command(
                &core,
                asker.clone(),
                origin,
                request.dir.clone(),
                Some(request.command.to_string()),
            )
            .await?;
            request.command = command;
            request.dir = dir;
            request.unconfirmed = false;
        }
        check_command(&request.command)?;
        save_buffers(&core, asker.clone()).await?;
        run::start(&core, request, Some(asker)).await.map(drop)
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    let commands: [(&str, StaticPlace, &str, Handler); 5] = [
        (
            "compile.project",
            StaticPlace::Anywhere,
            "Compile from the project root, starting with the primary selection. \\[prefix.universal] runs it in a \
             terminal. It runs in the compilation buffer that ran last of those whose run is over (the \
             project's own buffer, or one that `compile.busy_another` made in its place); only when all of them \
             run, it asks whether to stop one or to use another buffer.",
            Handler::Async(compile_project),
        ),
        (
            "compile.here",
            StaticPlace::Anywhere,
            "Compile from the current directory, starting with the primary selection. \\[prefix.universal] runs it in a \
             terminal. The compilation buffer it runs in is as for `compile.project`.",
            Handler::Async(compile_here),
        ),
        (
            "compile.recompile",
            StaticPlace::Anywhere,
            "Run the last compilation again; \\[prefix.universal] edits its command first. A command taken from \
             a terminal (`terminal.to_compile`) shows in the compile prompt the first time, and does not run \
             if it is too long to show there whole.",
            Handler::Async(recompile),
        ),
        (
            "compile.prompt_dir",
            StaticPlace::States(&["prompt:compile-command"]),
            "In the compile prompt (`compile.project`, `compile.here`): read another directory and ask again \
             there.",
            Handler::Sync(|cx, _, _| dir_pivot::pivot_dir(cx)),
        ),
        (
            "compile.prompt_root",
            StaticPlace::States(&["prompt:compile-command"]),
            "In the compile prompt (`compile.project`, `compile.here`): move the prompt to the project root, \
             or back to where it started.",
            Handler::Sync(|cx, _, _| dir_pivot::pivot_root(cx)),
        ),
    ];
    for (name, place, doc, handler) in commands {
        reg.command(CommandDef::at(place, name, doc, handler))?;
    }
    run::subscribe(reg, EventKind::BufferCreated, BufferKinds::PROMPT, offer_tasks);
    let shell = reg.keymap(SHELL_MAP);
    define(
        reg,
        COMPILE_PROMPT_MAP,
        Some(Arc::from(
            "Compile prompts: the shell prompt's keys and the directory pivots.",
        )),
        Some(&[shell]),
    )?;
    Ok(())
}
