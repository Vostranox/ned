// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! A stopped thread can still have an unsent draft. Ask about the agent and draft together.

use std::panic::Location;
use std::rc::Rc;

use ned_base::{CancelToken, SessionId, SubId};
use ned_core::command::args::{ArgSpec, ArgValue};
use ned_core::event::bus::{BufferKinds, Scope, SubOptions, Subscription, subscribe_with};
use ned_core::event::kinds::EventKind;
use ned_core::prompt::{self, Asker};
use ned_core::registry::Registrar;
use ned_core::value::{Callback, ScriptError, ScriptFn, ScriptTask, SourceLoc, Value};
use ned_core::{AsyncCx, CmdError};

use super::{buffer, sessions};
use crate::hub;

#[derive(Clone, Copy, Debug)]
enum Query {
    Kill,
    Exit,
}

impl Query {
    fn question(
        self,
        core: &AsyncCx,
        args: &[Value],
    ) -> Result<Option<(Vec<SessionId>, String)>, ScriptError> {
        core.update(|cx| {
            let ed = cx.editor();
            match self {
                Query::Kill => {
                    let b = args.first()?.as_buffer()?;
                    let runs = sessions::running(ed, b);
                    let draft = ned_core::session::recipe::agent_draft(ed, b).is_some();
                    let name = buffer::shown(ed.buffers.get(b)?.name());
                    let question = match (runs, draft) {
                        (true, true) => Some(format!("Kill agent {name} and discard its draft? ")),
                        (true, false) => Some(hub::kill_question(&name)),
                        (false, true) => Some(format!("Discard the draft in {name}? ")),
                        (false, false) => None,
                    }?;
                    Some((hub::session_in(ed, b).into_iter().collect(), question))
                }
                Query::Exit => {
                    let (ids, names) = hub::running_acp(ed);
                    Some((ids, exit_question(&names)?))
                }
            }
        })
        .map_err(|_| ScriptError::Cancelled)
    }

    async fn ask(self, core: AsyncCx, args: Vec<Value>, cancel: CancelToken) -> Result<Value, ScriptError> {
        let mut pending = self.question(&core, &args)?;
        while let Some((ids, question)) = pending {
            let asker = Asker::for_task(&core, cancel.clone())
                .map_err(|_| ScriptError::Cancelled)?
                .ok_or(ScriptError::Cancelled)?;
            let spec = ArgSpec::YesNo {
                prompt: question.into(),
            };
            match prompt::ask(&core, asker, &spec, None).await {
                Ok(ArgValue::Bool(true)) => {}
                Ok(_) => return Ok(Value::Bool(false)),
                Err(CmdError::Quit) => return Err(CmdError::Quit.into_script(core.interrupt_key())),
                Err(_) => return Err(ScriptError::Cancelled),
            }
            pending = self.question(&core, &args)?;
            if pending.as_ref().is_some_and(|(now, _)| *now == ids) {
                break;
            }
        }
        Ok(Value::Bool(true))
    }
}

fn exit_question(names: &[String]) -> Option<String> {
    let agents = match names.len() {
        0 => return None,
        1 => "1 ACP agent is running".to_owned(),
        n => format!("{n} ACP agents are running"),
    };
    Some(format!("{agents} ({}); kill and exit? ", names.join(", ")))
}

impl ScriptFn for Query {
    fn call(&self, core: &AsyncCx, args: Vec<Value>) -> Result<Value, ScriptError> {
        Ok(Value::Bool(self.question(core, &args)?.is_none()))
    }

    fn start(&self, core: &AsyncCx, args: Vec<Value>, cancel: CancelToken) -> ScriptTask {
        Box::pin(self.ask(core.clone(), args, cancel))
    }

    fn origin(&self) -> SourceLoc {
        SourceLoc::of(Location::caller())
    }
}

pub(super) fn install(reg: &mut Registrar<'_>) {
    let owner = reg.unit();
    for (kind, query) in [
        (EventKind::BufferKillQuery, Query::Kill),
        (EventKind::ExitQuery, Query::Exit),
    ] {
        subscribe_with(
            reg,
            Subscription {
                id: SubId::default(),
                kind,
                priority: 0,
                scope: Scope::Global,
                once: false,
                is_async: true,
                callback: Callback::Script(Rc::new(query)),
                owner,
            },
            SubOptions {
                kinds: matches!(query, Query::Kill).then(BufferKinds::all),
                about: None,
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_exit_names_the_agents_that_run() {
        assert_eq!(exit_question(&[]), None);
        assert_eq!(
            exit_question(&["ned/codex".to_owned()]).as_deref(),
            Some("1 ACP agent is running (ned/codex); kill and exit? ")
        );
        assert_eq!(
            exit_question(&["ned/codex".to_owned(), "ned/gemini".to_owned()]).as_deref(),
            Some("2 ACP agents are running (ned/codex, ned/gemini); kill and exit? ")
        );
    }
}
