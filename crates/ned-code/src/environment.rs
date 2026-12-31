// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Session environment changes override `env.vars` until that option changes the variable.
//! ned's own exports can still take precedence. Running programs keep their environment.

use std::ffi::{OsStr, OsString};
use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_complete::environment::{secret, shown_value};
use ned_complete::session::{self, Choice, SessionSpec};
use ned_complete::source::fixed::StaticSource;
use ned_complete::source::{Candidate, Category};
use ned_core::command::args::{ArgSpec, ArgValue, Args, Initial};
use ned_core::exec::valid_name;
use ned_core::prompt::{self, Asker, history};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::{AsyncCx, CmdError, CmdResult, CommandDef, Cx, Handler, Invocation};
use ned_lsp::{ServerHandle, ServerPhase};
use ned_platform::env::same_name;
use ned_proc::{ChildContext, EnvPolicy};

use crate::attach;

fn environment(env: &EnvPolicy) -> Vec<(String, String)> {
    let mut vars: Vec<(String, String)> = env
        .build(ChildContext::Job, &[])
        .into_iter()
        .map(|(name, value)| {
            (
                name.to_string_lossy().into_owned(),
                value.to_string_lossy().into_owned(),
            )
        })
        .collect();
    vars.sort();
    vars
}

/// Windows ignores ASCII case in environment variable names.
fn value_of<'a>(vars: &'a [(String, String)], name: &str) -> Option<&'a str> {
    vars.iter()
        .find(|(var, _)| same_name(OsStr::new(var), OsStr::new(name)))
        .map(|(_, value)| value.as_str())
}

async fn read_name(
    core: &AsyncCx,
    inv: &Invocation,
    prompt: &str,
    vars: &[(String, String)],
    new: bool,
) -> Result<Option<String>, CmdError> {
    let candidates = vars
        .iter()
        .map(|(name, value)| Candidate::new(name.as_str()).with_annotation(shown_value(name, value)))
        .collect();
    let spec = SessionSpec {
        require_match: !new,
        ..SessionSpec::new(
            prompt,
            Rc::new(StaticSource::new("environment", Category::Text, candidates)),
        )
    };
    let name = match session::pick(core, Asker::of(inv), spec).await? {
        Choice::Candidate(chosen) => chosen.text.to_string(),
        Choice::Input(typed) => typed.trim().to_owned(),
    };
    if name.is_empty() {
        return Ok(None);
    }
    if !valid_name(&name) {
        return Err(CmdError::user(format!("{name:?} is not a variable name")));
    }
    Ok(Some(name))
}

async fn yes(core: &AsyncCx, inv: &Invocation, question: String) -> Result<bool, CmdError> {
    let spec = ArgSpec::YesNo {
        prompt: Arc::from(question),
    };
    Ok(matches!(
        prompt::ask(core, Asker::of(inv), &spec, None).await?,
        ArgValue::Bool(true)
    ))
}

fn running_servers(cx: &mut Cx<'_>) -> Vec<ServerHandle> {
    attach::servers(cx.editor())
        .into_iter()
        .filter(|server| {
            !matches!(
                server.phase(),
                ServerPhase::ShuttingDown | ServerPhase::Stopped | ServerPhase::Failed
            )
        })
        .collect()
}

fn count(n: usize, one: &str, many: &str) -> String {
    if n == 1 {
        format!("1 {one}")
    } else {
        format!("{n} {many}")
    }
}

fn said(name: &str, before: Option<&str>, after: Option<&str>) -> String {
    let hidden = secret(name);
    let now = match after {
        Some(_) if hidden => format!("{name} set (value hidden)"),
        Some(value) => format!("{name}={value}"),
        None => format!("{name} unset"),
    };
    let was = match before {
        Some(value) if Some(value) == after => " (unchanged)".to_owned(),
        Some(_) if hidden => " (was set)".to_owned(),
        Some(value) => format!(" (was {value})"),
        None => " (was not set)".to_owned(),
    };
    if same_name(OsStr::new(name), OsStr::new("TERM")) {
        format!("{now}{was} for helper jobs started from now on")
    } else {
        format!("{now}{was} for programs started from now on")
    }
}

fn overridden(name: &str, now: Option<&str>) -> String {
    let kept = match now {
        Some(_) if secret(name) => "its value",
        Some(value) => value,
        None => "it unset",
    };
    if same_name(OsStr::new(name), OsStr::new("TERM")) {
        format!("; helper jobs keep {kept}, terminals use their own TERM")
    } else {
        format!("; ned sets {name} for its programs itself, so they keep {kept}")
    }
}

async fn change(
    core: &AsyncCx,
    inv: &Invocation,
    name: String,
    before: Option<String>,
    after: Option<String>,
) -> CmdResult {
    let servers = core.update(|cx| {
        let env = &cx.services().env;
        env.set_user_var(OsString::from(&name), after.as_ref().map(OsString::from));
        let vars = environment(env);
        let now = value_of(&vars, &name);
        let terminals = cx
            .services()
            .jobs
            .list()
            .iter()
            .filter(|job| matches!(job.context, ChildContext::Term | ChildContext::Agent))
            .count();
        let mut line = said(&name, before.as_deref(), after.as_deref());
        if now != after.as_deref() {
            line.push_str(&overridden(&name, now));
        }
        if terminals > 0 {
            line.push_str(&format!(
                "; {} keep the old value",
                count(terminals, "open terminal", "open terminals")
            ));
        }
        cx.editor().message(line);
        running_servers(cx)
    })?;
    if servers.is_empty() {
        return Ok(());
    }
    let question = format!(
        "{} keep the old value; restart (lsp.restart)?",
        count(
            servers.len(),
            "running language server",
            "running language servers"
        )
    );
    if !yes(core, inv, question).await? {
        return Ok(());
    }
    core.update(|cx| {
        let mut names = Vec::new();
        for server in &servers {
            // The last attached buffer may have closed while the question was open.
            if let Some(&buffer) = attach::buffers_of(cx.editor(), server).first() {
                let _ = attach::restart_server(cx, server, buffer);
                names.push(server.name());
            }
        }
        if !names.is_empty() {
            cx.editor()
                .message(format!("[lsp] restarting {}", names.join(", ")));
        }
    })?;
    Ok(())
}

fn set(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let vars = environment(&core.services().env);
        let Some(name) = read_name(&core, &inv, "Setenv: ", &vars, true).await? else {
            return Ok(());
        };
        let before = value_of(&vars, &name).map(str::to_owned);
        let spec = ArgSpec::Text {
            prompt: Arc::from(format!("Set {name} to: ")),
            // The name may not tell that the value holds a secret (a URL with a password in it).
            history: Some(Arc::from(history::NONE)),
            initial: if secret(&name) {
                Initial::Masked
            } else {
                Initial::Text(Arc::from(before.as_deref().unwrap_or("")))
            },
        };
        let ArgValue::Text(value) = prompt::ask(&core, Asker::of(&inv), &spec, None).await? else {
            return Ok(());
        };
        let after = if value.is_empty() {
            let unset = yes(
                &core,
                &inv,
                format!("Unset {name} (n sets it to the empty string)?"),
            )
            .await?;
            (!unset).then(String::new)
        } else {
            Some(value.to_string())
        };
        change(&core, &inv, name, before, after).await
    })
}

fn unset(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let vars = environment(&core.services().env);
        let Some(name) = read_name(&core, &inv, "Unsetenv: ", &vars, false).await? else {
            return Ok(());
        };
        let before = value_of(&vars, &name).map(str::to_owned);
        change(&core, &inv, name, before, None).await
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.command(CommandDef::anywhere(
        "env.set",
        "Set an environment variable for the programs ned starts from now on, and for ned's own lookups: \
         choose a variable (or type a new name), then edit its value; an empty value asks whether to unset \
         it. It lasts for the session, over `env.vars` until that option \
         changes the variable; programs already running keep their \
         environment, and running language servers can be restarted to get it.",
        Handler::Async(set),
    ))?;
    reg.command(CommandDef::anywhere(
        "env.unset",
        "Unset an environment variable for the programs ned starts from now on, and for ned's own lookups, \
         also hiding the value ned started with. It lasts for the session, over `env.vars` until that option \
         changes the variable; \
         programs already running keep their environment.",
        Handler::Async(unset),
    ))?;
    Ok(())
}
