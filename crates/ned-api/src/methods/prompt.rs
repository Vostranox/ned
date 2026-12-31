// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Offer an agent's question as a notification first so typing meant for another window
//! cannot answer it. Identify the agent in the prompt too.

use std::sync::Arc;

use futures_util::future::BoxFuture;
use ned_api_proto::methods::{PromptAnswer, PromptAsk, PromptAskParams};
use ned_base::{CancelToken, ErrorKind};
use ned_core::command::{ArgSpec, ArgValue, Initial, SourceSpec};
use ned_core::prompt::{self, Asker, history, notify};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::{AsyncCx, CmdError};
use ned_rpc::RpcError;

use super::{Exec, MethodCx, failure, prompting, refused, typed};
use crate::server::policy::{CallerClass, Policy};
use crate::server::question::visible;

pub(crate) fn asker(core: &AsyncCx, cancel: CancelToken) -> Result<Asker, RpcError> {
    core.read(|r| Asker::focused(r.editor(), cancel))
        .map_err(|err| failure(&err))?
        .ok_or_else(|| refused(ErrorKind::Unsupported, "no frame to ask the user in"))
}

pub(crate) fn unanswered(err: &CmdError) -> RpcError {
    match err {
        CmdError::Quit | CmdError::Cancelled => refused(ErrorKind::UserRejected, "the user did not answer"),
        other => failure(other),
    }
}

pub(crate) fn text_spec(label: String) -> ArgSpec {
    ArgSpec::Text {
        prompt: Arc::from(label),
        history: Some(Arc::from(history::NONE)),
        initial: Initial::Empty,
    }
}

fn yes_or_no(choices: &[String]) -> bool {
    let mut names: Vec<String> = choices.iter().map(|c| c.to_ascii_lowercase()).collect();
    names.sort_unstable();
    names == ["no", "yes"]
}

const OFFER: [&str; 2] = ["answer", "dismiss"];

fn ask(cx: MethodCx, params: PromptAskParams) -> BoxFuture<'static, Result<PromptAnswer, RpcError>> {
    Box::pin(async move {
        let cancel = cx.cancel.clone();
        let agent = (cx.caller.class == CallerClass::Agent).then(|| cx.caller.describe());
        prompting(&cx.core, cx.caller.id, move |core| {
            Box::pin(async move {
                let mut question = match params.title.as_deref() {
                    Some(title) => format!("{title}: {}", params.question.trim_end()),
                    None => params.question.trim_end().to_owned(),
                };
                if let Some(agent) = agent {
                    let words: Vec<&str> = question.split_whitespace().collect();
                    question = format!("{agent} asks: {}", visible(&words.join(" ")));
                    // A long prompt can scroll the agent's name out of view.
                    if !core
                        .update(|cx| notify::fits(cx, &question))
                        .map_err(|e| failure(&e))?
                    {
                        return Err(refused(
                            ErrorKind::TooLarge,
                            "the question is too long to show whole",
                        ));
                    }
                    let picked = notify::choose(&core, &question, &OFFER, &cancel)
                        .await
                        .map_err(|e| failure(&e))?;
                    if picked != Some(0) {
                        return Err(unanswered(&CmdError::Cancelled));
                    }
                }
                question.push(' ');
                let asker = asker(&core, cancel)?;
                let spec = if yes_or_no(&params.choices) {
                    ArgSpec::YesNo {
                        prompt: Arc::from(question),
                    }
                } else if params.choices.is_empty() {
                    text_spec(question)
                } else {
                    let choices = params.choices.iter().map(|c| Arc::from(c.as_str())).collect();
                    ArgSpec::Choose {
                        prompt: Arc::from(question),
                        source: SourceSpec::Static(choices),
                    }
                };
                let answer = prompt::ask(&core, asker, &spec, None)
                    .await
                    .map_err(|e| unanswered(&e))?;
                let answer = match answer {
                    ArgValue::Bool(true) => "yes".to_owned(),
                    ArgValue::Bool(false) => "no".to_owned(),
                    ArgValue::Text(text) => text.to_string(),
                    other => format!("{other:?}"),
                };
                Ok(PromptAnswer { answer })
            })
        })
        .await?
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.api_method(typed::<PromptAsk>(Exec::Task, false, Policy::Allow, ask));
    Ok(())
}
