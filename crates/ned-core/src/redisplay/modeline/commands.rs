// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use futures_util::future::LocalBoxFuture;
use ned_base::Kinded;

use super::*;
use crate::command::StaticPlace;
use crate::command::args::{ArgSpec, ArgValue, Args, SourceSpec};
use crate::command::def::{CommandDef, Handler};
use crate::command::dispatch::run_nested;
use crate::command::invocation::{Invocation, InvokeOrigin};
use crate::event::hooks::HookErrors;
use crate::help::DESCRIBE_MINOR_MODE;
use crate::mode::activate::{set_global_minor, set_minor};
use crate::mode::def::ModeKind;
use crate::option::store::set_now;
use crate::option::{OptScope, SetRequest, Source};
use crate::prompt::{self, Asker};
use crate::space;
use crate::view::tab;

pub const TOGGLE_MINOR_MODES: &str = "modeline.toggle_minor_modes";

pub const MINOR_MODE_MENU: &str = "modeline.minor_mode_menu";

pub const SELECT_TAB: &str = "modeline.select_tab";

pub const SELECT_SPACE: &str = "modeline.select_space";

pub const CLOSE_TAB: &str = "modeline.close_tab";

pub const VISIT_PROJECT_ROOT: &str = "modeline.visit_project_root";

const TURN_OFF: &str = "Turn off minor mode";
const HELP: &str = "Help for minor mode";

fn toggle_minor_modes(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let ed = cx.editor();
    let option = ed
        .reg
        .options
        .id(MINOR_MODES_EXPANDED.name)
        .ok_or_else(|| CmdError::user("The mode line's options are not defined"))?;
    let expanded = opt(ed, MINOR_MODES_EXPANDED, inv.buffer, inv.view);
    let request = SetRequest {
        option,
        scope: OptScope::Buffer(inv.buffer),
        value: Some(Value::Bool(!expanded)),
        source: Source::Session,
    };
    set_now(cx, request).map_err(|err| CmdError::failed(err.kind(), &err))
}

fn named(ed: &Editor, args: &Args) -> Option<Result<Indicator, CmdError>> {
    let name = match args.get(0)? {
        ArgValue::Text(name) | ArgValue::Value(Value::Str(name)) => name,
        _ => return Some(Err(CmdError::user("The argument is not a minor mode's name"))),
    };
    let minor = ed
        .reg
        .modes
        .id(name)
        .filter(|&mode| ed.reg.modes.get(mode).is_some_and(|def| !def.is_major()))
        .map(Indicator::Mode);
    let found = minor.or_else(|| feature_lighter(ed, name).map(|def| Indicator::Feature(def.name)));
    Some(found.ok_or_else(|| CmdError::user(format!("No minor mode named {name}"))))
}

fn minor_mode_menu(core: AsyncCx, inv: Invocation, args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let (indicator, read) = match core.read(|r| named(r.editor(), &args))? {
            Some(indicator) => (indicator?, None),
            None => {
                let (indicator, read) = read_indicator(&core, &inv).await?;
                (indicator, Some(read))
            }
        };
        let titled = core.read(|r| menu_of(r.editor(), indicator, read.as_deref()))?;
        let Some((title, name)) = titled? else {
            core.update(|cx| cx.editor().message("No menu available"))?;
            return Ok(());
        };
        let items: Arc<[Arc<str>]> = Arc::from([Arc::from(TURN_OFF), Arc::from(HELP)]);
        let spec = ArgSpec::Choose {
            prompt: Arc::from(format!("{title}: ")),
            source: SourceSpec::Static(items),
        };
        let cancel = inv.cancel.child();
        core.update(|cx| state(cx.editor()).menu = Some((inv.id, cancel.clone())))?;
        let asker = Asker {
            cancel,
            ..Asker::of(&inv)
        };
        let chosen = prompt::ask(&core, asker, &spec, None).await;
        core.update(|cx| {
            let menu = &mut state(cx.editor()).menu;
            if menu.as_ref().is_some_and(|(id, _)| *id == inv.id) {
                *menu = None;
            }
        })?;
        let chosen = match chosen {
            Ok(ArgValue::Text(item)) => item,
            // A second press on a lighter dismisses the menu.
            Err(CmdError::Cancelled) => return Ok(()),
            Err(err) => return Err(err),
            Ok(_) => return Err(CmdError::user("Nothing was chosen")),
        };
        match &*chosen {
            TURN_OFF => core.update(|cx| turn_off(cx, &inv, indicator))?,
            HELP => {
                let help = core
                    .read(|r| r.editor().reg.commands.id(DESCRIBE_MINOR_MODE))?
                    .ok_or_else(|| CmdError::user(format!("{DESCRIBE_MINOR_MODE} is not defined")))?;
                let args = Args(smallvec::smallvec![ArgValue::Text(name)]);
                run_nested(&core, &inv, help, InvokeOrigin::Menu, Some(args)).await
            }
            other => Err(CmdError::user(format!("No menu item {other}"))),
        }
    })
}

fn lighter_choices(ed: &Editor, shown: &[(Indicator, String)]) -> Arc<[Arc<str>]> {
    shown
        .iter()
        .map(|(indicator, lighter)| {
            if shown.iter().filter(|(_, s)| s == lighter).nth(1).is_none() {
                return Arc::from(lighter.as_str());
            }
            let name = match indicator {
                Indicator::Feature(name) => *name,
                Indicator::Mode(id) => ed.reg.modes.get(*id).map_or("", |d| &*d.name),
            };
            Arc::from(format!("{lighter} ({name})"))
        })
        .collect()
}

async fn read_indicator(core: &AsyncCx, inv: &Invocation) -> Result<(Indicator, String), CmdError> {
    let shown = core.read(|r| indicators(r.editor(), inv.view))?;
    if shown.is_empty() {
        return Err(CmdError::user("No minor mode shows a lighter here"));
    }
    let lighters = core.read(|r| lighter_choices(r.editor(), &shown))?;
    let spec = ArgSpec::Choose {
        prompt: Arc::from("Minor mode indicator: "),
        source: SourceSpec::Static(Arc::clone(&lighters)),
    };
    let chosen = match prompt::ask(core, Asker::of(inv), &spec, None).await? {
        ArgValue::Text(lighter) => lighter,
        _ => return Err(CmdError::user("Nothing was chosen")),
    };
    shown
        .into_iter()
        .zip(lighters.iter())
        .find_map(|(entry, label)| (*label == chosen).then_some(entry))
        .ok_or_else(|| CmdError::user(format!("No minor mode shows {chosen}")))
}

fn menu_of(
    ed: &Editor,
    indicator: Indicator,
    read: Option<&str>,
) -> Result<Option<(String, Arc<str>)>, CmdError> {
    let name: Arc<str> = match indicator {
        Indicator::Mode(mode) => ed
            .reg
            .modes
            .get(mode)
            .map(|def| Arc::clone(&def.name))
            .ok_or_else(|| CmdError::user("The minor mode is gone"))?,
        Indicator::Feature(name) => {
            let def = feature_lighter(ed, name).ok_or_else(|| CmdError::user("The lighter is gone"))?;
            if def.off.is_none() {
                return Ok(None);
            }
            Arc::from(name)
        }
    };
    let symbol = if name.ends_with("-mode") {
        name.to_string()
    } else {
        format!("{name}-mode")
    };
    let words: Vec<String> = symbol.split('-').map(capitalized_word).collect();
    let title = format!("{} - {}", read.unwrap_or(&symbol), words.join(" "));
    Ok(Some((title, name)))
}

fn capitalized_word(word: &str) -> String {
    let mut chars = word.chars();
    chars.next().map_or_else(String::new, |first| {
        first
            .to_uppercase()
            .chain(chars.flat_map(char::to_lowercase))
            .collect()
    })
}

fn turn_off(cx: &mut Cx<'_>, inv: &Invocation, indicator: Indicator) -> CmdResult {
    match indicator {
        Indicator::Mode(mode) => {
            let global = cx
                .editor()
                .reg
                .modes
                .get(mode)
                .is_some_and(|def| def.kind == ModeKind::Minor { global: true });
            if global {
                set_global_minor(cx, mode, false, HookErrors::Report)?;
            } else {
                set_minor(cx, inv.buffer, mode, false, HookErrors::Report)?;
            }
            Ok(())
        }
        Indicator::Feature(name) => {
            let off = feature_lighter(cx.editor(), name)
                .and_then(|def| def.off)
                .ok_or_else(|| CmdError::user(format!("{name} cannot be turned off")))?;
            off(cx, inv.view)
        }
    }
}

fn tab_index(args: &Args) -> Result<usize, CmdError> {
    let index = match args.get(0) {
        Some(ArgValue::Number(n) | ArgValue::Value(Value::Int(n))) => Some(*n),
        _ => None,
    };
    index
        .and_then(|n| usize::try_from(n).ok())
        .ok_or_else(|| CmdError::user("The argument is not a tab's index"))
}

fn select_tab(cx: &mut Cx<'_>, inv: &Invocation, args: &Args) -> CmdResult {
    let index = tab_index(args)?;
    tab::select_tab(cx.editor(), inv.frame, index).map_err(|err| CmdError::failed(err.kind(), &err))
}

fn close_tab(cx: &mut Cx<'_>, inv: &Invocation, args: &Args) -> CmdResult {
    let index = tab_index(args)?;
    tab::close_tab(cx.editor(), inv.frame, index).map_err(|err| CmdError::failed(err.kind(), &err))
}

fn select_space(cx: &mut Cx<'_>, inv: &Invocation, args: &Args) -> CmdResult {
    let name = match args.get(0) {
        Some(ArgValue::Text(name) | ArgValue::Value(Value::Str(name))) => name,
        _ => return Err(CmdError::user("The argument is not a space's name")),
    };
    let ed = cx.editor();
    let id = space::named(ed, name).ok_or_else(|| CmdError::user(format!("No space named {name}")))?;
    Ok(space::switch(ed, inv.frame, id)?)
}

fn visit_project_root(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let root = core.read(|r| {
            let ed = r.editor();
            let dir = crate::view::directory_of(ed, inv.view, inv.buffer)?;
            crate::project::root::lookup(ed, dir).map(|root| root.dir.clone())
        })?;
        let root = root.ok_or_else(|| CmdError::user("Not in a project"))?;
        crate::files::visit::find(&core, inv.view, &root, &inv.cancel)
            .await
            .map(drop)
    })
}

pub(super) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.command(CommandDef::anywhere(
        TOGGLE_MINOR_MODES,
        "List the minor modes' lighters in this buffer's mode line, or count them again \
         (mouse-1 on the count).",
        Handler::Sync(toggle_minor_modes),
    ))?;
    reg.command(CommandDef::anywhere(
        MINOR_MODE_MENU,
        "Show the menu of a minor mode on here, read by its lighter: turn it off, or describe it \
         (mouse-1 on a lighter).",
        Handler::Async(minor_mode_menu),
    ))?;
    reg.command(CommandDef::at(
        StaticPlace::Internal,
        SELECT_TAB,
        "Select the tab of the index given (mouse-1 on a tab's name in the mode line).",
        Handler::Sync(select_tab),
    ))?;
    reg.command(CommandDef::at(
        StaticPlace::Internal,
        SELECT_SPACE,
        "On a space mark of the bar (◇), switch this frame to that space (mouse-1 on the mark).",
        Handler::Sync(select_space),
    ))?;
    reg.command(CommandDef::at(
        StaticPlace::Internal,
        CLOSE_TAB,
        "Close the tab of the index given (mouse-2 on a tab's name in the mode line).",
        Handler::Sync(close_tab),
    ))?;
    reg.command(CommandDef::anywhere(
        VISIT_PROJECT_ROOT,
        "Open the root directory of this buffer's project (mouse-1 on the project's name in the mode line).",
        Handler::Async(visit_project_root),
    ))?;
    Ok(())
}
