// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Agent login uses the existing connection. Terminal login needs a fresh connection on success.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::rc::Rc;
use std::sync::Arc;

use ned_acp::conn::AuthChoice;
use ned_base::{BufferId, CancelToken, SessionId};
use ned_complete::session::pick_row;
use ned_complete::source::Candidate;
use ned_core::prompt::{Asker, choice};
use ned_core::runtime::TaskScope;
use ned_core::{AsyncCx, CmdError, Cx, Editor};
use ned_display::TermState;
use ned_term::manager::{self, Placement, TermKind, TermSpec};
use ned_term::record::TermEvent;

use super::launch::Adapter;
use super::{buffer, input, session};
use crate::hub;

/// These variables can change which programs or libraries run, so they need separate consent.
const LOADING: &[&str] = &[
    "PATH",
    "PATHEXT",
    "COMSPEC",
    "LD_PRELOAD",
    "LD_LIBRARY_PATH",
    "LD_AUDIT",
    "NODE_OPTIONS",
    "NODE_PATH",
    "PYTHONPATH",
    "PYTHONSTARTUP",
    "PYTHONHOME",
    "PERL5LIB",
    "PERL5OPT",
    "RUBYLIB",
    "RUBYOPT",
    "BASH_ENV",
    "ENV",
    "ZDOTDIR",
    "GIT_EXEC_PATH",
];

fn changes_loading(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    upper.starts_with("DYLD_") || LOADING.contains(&upper.as_str())
}

pub(crate) fn required(cx: &mut Cx<'_>, id: SessionId, choices: Vec<AuthChoice>) {
    let Some(questions) = hub::acp_ref(cx.editor(), id).map(|link| link.questions.clone()) else {
        return;
    };
    cx.spawn(TaskScope::Detached, "agents.acp_login", move |core| {
        Box::pin(async move {
            let login = login(&core, id, &questions, &choices).await;
            if let Err(err) = login
                && !questions.is_cancelled()
            {
                let _ = core.update(|cx| session::not_logged_in(cx, id, &err));
            }
        })
    });
}

fn description(choice: &AuthChoice) -> Option<String> {
    match choice {
        AuthChoice::Agent { description, .. } | AuthChoice::Terminal { description, .. } => {
            description.as_deref().map(buffer::first_line)
        }
    }
}

/// Only ordinary draft edits reach here. Streaming output must not delay login.
pub(super) fn edited(cx: &mut Cx<'_>, b: BufferId) {
    let now = cx.services().clock.now();
    let ed = cx.editor();
    if let Some(link) = hub::session_in(ed, b).and_then(|id| hub::acp_link(ed, id)) {
        link.last_edit = Some(now);
        link.login_requested = false;
    }
}

/// Show the question for this conversation. The answer still needs a fresh key.
pub(crate) fn request_login(ed: &mut Editor, id: SessionId) -> bool {
    if session::buffer_of(ed, id).is_none_or(|b| !hub::looking_at(ed, b)) {
        return false;
    }
    let Some(link) = hub::acp_link(ed, id).filter(|link| link.awaiting_login()) else {
        return false;
    };
    link.login_requested = true;
    true
}

/// Withdrawing a question for typing leaves this login step pending on the same connection.
async fn ask_login<T, F: Future<Output = Result<T, CmdError>>>(
    core: &AsyncCx,
    id: SessionId,
    questions: &CancelToken,
    ask: impl Fn(Asker) -> F,
) -> Result<T, CmdError> {
    loop {
        let (asker, _input) = choice::wait_to_offer(core, questions, "agents.acp_login", move |ed, now| {
            let b = session::buffer_of(ed, id)?;
            let link = hub::acp_ref(ed, id)?;
            if !hub::looking_at(ed, b) || (!link.login_requested && !input::empty_draft(ed, b)) {
                return None;
            }
            // History and programmatic edits can empty the draft without a keypress.
            Some(link.last_edit.map_or(now, |t| t + choice::REST))
        })
        .await?
        .ok_or_else(hub::gone)?;
        let answer = ask(asker).await;
        questions.check()?;
        if !matches!(answer, Err(CmdError::Cancelled)) {
            return answer;
        }
        core.update(|cx| {
            if let Some(link) = hub::acp_link(cx.editor(), id) {
                link.login_requested = false;
            }
        })?;
    }
}

async fn login(
    core: &AsyncCx,
    id: SessionId,
    questions: &CancelToken,
    choices: &[AuthChoice],
) -> Result<(), CmdError> {
    let adapter = core
        .read(|r| hub::acp_ref(r.editor(), id).map(|link| link.adapter.clone()))?
        .ok_or_else(hub::gone)?;
    let label = &adapter.label;
    let names = super::choice_labels(choices.iter().map(|choice| match choice {
        AuthChoice::Agent { name, id, .. } | AuthChoice::Terminal { name, id, .. } => {
            (name.as_str(), "", id.0.as_ref())
        }
    }));
    let index = if choices.len() == 1 {
        0
    } else {
        let prompt = format!("Log in to {label} with: ");
        let rows: Vec<_> = names
            .iter()
            .cloned()
            .zip(choices)
            .map(|(name, choice)| {
                let row = Candidate::new(name);
                match description(choice) {
                    Some(text) => row.with_annotation(text),
                    None => row,
                }
            })
            .collect();
        ask_login(core, id, questions, |asker| {
            pick_row(core, asker, &prompt, rows.clone())
        })
        .await?
    };
    let named = &names[index];
    let detail = description(&choices[index]).map_or_else(String::new, |s| format!("{s} "));
    match &choices[index] {
        AuthChoice::Agent { id: method, .. } => {
            let question = format!("{label} asks you to log in ({named}). {detail}Log in now? ");
            yes_or_quit(core, id, questions, &question).await?;
            core.update(|cx| session::authenticate(cx, id, method.clone(), named))?
        }
        AuthChoice::Terminal {
            args, append, env, ..
        } => {
            let argv = argv(&adapter, args, *append);
            let sets = if env.is_empty() {
                String::new()
            } else {
                let all: Vec<String> = env.iter().map(|(k, v)| format!("{k}={v}")).collect();
                format!(", setting {}", all.join(" "))
            };
            let line = buffer::shown(&format!("{}{sets}", argv.join(" ")));
            let question = format!("{detail}Log in to {label} ({named}) in a terminal: {line}? ");
            yes_or_quit(core, id, questions, &question).await?;
            let (loading, mut sets): (BTreeMap<_, _>, BTreeMap<_, _>) =
                env.iter().partition(|(name, _)| changes_loading(name));
            if !loading.is_empty() {
                let names: Vec<&str> = loading.keys().map(|name| name.as_str()).collect();
                let question = format!(
                    "The login also sets {}, which change what runs. Set them too? ",
                    buffer::shown(&names.join(", "))
                );
                if ask_login(core, id, questions, |asker| {
                    choice::trusts(core, asker, &question)
                })
                .await?
                {
                    sets.extend(loading);
                }
            }
            let env = variables(&adapter, &sets);
            core.update(|cx| in_terminal(cx, id, argv, env))?
        }
    }
}

/// Keep each argument separate for the platform launcher, including for npm's Windows shims.
fn argv(adapter: &Adapter, args: &[String], append: bool) -> Vec<String> {
    // Qwen replaces --acp with its login flags. Keep any wrapper script and its arguments.
    let base = adapter
        .args
        .iter()
        .filter(|arg| append || arg.as_ref() != "--acp");
    std::iter::once(&adapter.command)
        .chain(base)
        .map(|word| word.to_string())
        .chain(args.iter().cloned())
        .collect()
}

/// Login variables override the adapter's defaults.
fn variables(adapter: &Adapter, sets: &BTreeMap<&String, &String>) -> Vec<(OsString, Option<OsString>)> {
    let own = adapter
        .env
        .iter()
        .map(|(name, value)| (OsString::from(&**name), OsString::from(&**value)));
    let sets = sets
        .iter()
        .map(|(name, value)| (OsString::from(name), OsString::from(value)));
    own.chain(sets).map(|(name, value)| (name, Some(value))).collect()
}

async fn yes_or_quit(
    core: &AsyncCx,
    id: SessionId,
    questions: &CancelToken,
    question: &str,
) -> Result<(), CmdError> {
    if ask_login(core, id, questions, |asker| choice::trusts(core, asker, question)).await? {
        Ok(())
    } else {
        Err(CmdError::Quit)
    }
}

fn in_terminal(
    cx: &mut Cx<'_>,
    id: SessionId,
    argv: Vec<String>,
    env: Vec<(OsString, Option<OsString>)>,
) -> Result<(), CmdError> {
    let ed = cx.editor();
    let thread = session::buffer_of(ed, id)
        .and_then(|b| buffer::thread(ed, b).cloned())
        .ok_or_else(hub::gone)?;
    let login = manager::spawn(
        cx,
        TermSpec {
            name: Arc::from(format!("{} login", thread.kind)),
            kind: TermKind::Login,
            argv: argv.into_iter().map(OsString::from).collect(),
            cwd: thread.cwd,
            env,
            placement: Placement::Popup,
            state: TermState::Char,
            follow: false,
        },
    )?;
    let listener: manager::TermListener = Rc::new(move |cx: &mut Cx<'_>, b: BufferId, event: &TermEvent| {
        if let TermEvent::Exited(exit) = event {
            let login = if exit.success() {
                Ok(())
            } else {
                Err(ned_term::lifecycle::how_it_ended(exit))
            };
            session::login_ended(cx, id, b, login);
        }
    });
    manager::subscribe(cx, login, listener)?;
    session::login_started(cx, id, login);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn variables_that_change_what_runs_are_known_in_any_case() {
        for name in [
            "PATH",
            "path",
            "LD_PRELOAD",
            "DYLD_INSERT_LIBRARIES",
            "NODE_OPTIONS",
            "PathExt",
        ] {
            assert!(changes_loading(name), "{name}");
        }
        for name in ["CODEX_HOME", "HOME", "TERM", "OPENAI_API_KEY"] {
            assert!(!changes_loading(name), "{name}");
        }
    }

    #[test]
    fn a_login_appends_to_the_adapters_command_and_its_variables_win() {
        let adapter = Adapter {
            command: Arc::from("codex-acp"),
            args: vec![Arc::from("--quiet")],
            env: BTreeMap::from([
                (Arc::from("CODEX_HOME"), Arc::from("/work/codex")),
                (Arc::from("MODE"), Arc::from("agent")),
            ]),
            settings: Default::default(),
            label: Arc::from("Codex"),
        };
        assert_eq!(
            argv(&adapter, &["login".to_owned()], true),
            ["codex-acp", "--quiet", "login"]
        );
        let qwen = super::super::launch::Adapters::bundled();
        assert_eq!(
            argv(&qwen.0["qwen"], &["--auth-type=openai".to_owned()], false),
            ["qwen", "--auth-type=openai"]
        );
        let (name, value) = ("MODE".to_owned(), "login".to_owned());
        let env = variables(&adapter, &BTreeMap::from([(&name, &value)]));
        let var = |name: &str| {
            let last = env.iter().rfind(|(n, _)| n == name);
            last.and_then(|(_, value)| value.as_deref()?.to_str())
        };
        assert_eq!(var("CODEX_HOME"), Some("/work/codex"));
        assert_eq!(var("MODE"), Some("login"));
    }
}
