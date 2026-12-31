// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! `askpass.read` for Git and SSH. Masked reads run as commands so they receive
//! queued keys even during a section refresh and keep them out of lossage.

use std::ffi::OsString;
use std::pin::pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::future::{BoxFuture, LocalBoxFuture};
use ned_api_proto::methods::{AskpassParams, AskpassRead, PromptAnswer};
use ned_base::CancelToken;
use ned_core::command::args::Initial;
use ned_core::command::dispatch::{self, ResolvedCall};
use ned_core::command::{ArgSpec, ArgValue, Args, InvokeOrigin, Prefix, StaticPlace};
use ned_core::prompt::{self, Asker, choice, history};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::{AsyncCx, CmdError, CmdFlags, CmdResult, CommandDef, Editor, Handler, Invocation};
use ned_rpc::RpcError;
use rustc_hash::FxHashMap;
use tokio::sync::oneshot;

use super::prompt::{asker, text_spec, unanswered};
use super::{Exec, MethodCx, failure, focused_window, invocation, prompting, typed};
use crate::server::policy::Policy;
use crate::server::server;

pub fn askpass_env(ed: &Editor) -> Vec<(OsString, OsString)> {
    let Some(endpoint) = server(ed).and_then(|s| s.endpoint().cloned()) else {
        return Vec::new();
    };
    let Some(helper) = endpoint.askpass else {
        return Vec::new();
    };
    vec![
        ("GIT_ASKPASS".into(), helper.clone().into_os_string()),
        ("SSH_ASKPASS".into(), helper.into_os_string()),
        ("SSH_ASKPASS_REQUIRE".into(), "force".into()),
        ("NED_SOCKET".into(), endpoint.socket.as_os_str().to_owned()),
    ]
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    Password,
    YesNo,
    Text,
}

impl Kind {
    pub fn parse(name: &str) -> Option<Kind> {
        Some(match name {
            "password" => Kind::Password,
            "yes_no" => Kind::YesNo,
            "text" => Kind::Text,
            _ => return None,
        })
    }

    /// A quoted hostname like `fingerprint.example` can look like a host-key question.
    pub fn guess(prompt: &str) -> Kind {
        let lower = prompt.to_lowercase();
        let words = lower.split('\'').next().unwrap_or_default();
        let host_key = |s: &str| s.contains("(yes/no") || s.contains("fingerprint");
        let mut question = lower.as_str();
        // A contraction in "can't be established" does not open a quoted address.
        while let Some((prefix, quoted)) = question.split_once(" '")
            && let Some((_, rest)) = quoted.split_once('\'')
        {
            if host_key(prefix) {
                return Kind::YesNo;
            }
            question = rest;
        }
        if host_key(question) {
            Kind::YesNo
        } else if words.contains("username") || words.contains("user name") {
            Kind::Text
        } else {
            Kind::Password
        }
    }
}

pub const READ_MASKED: &str = "askpass.read_masked";

type Secret = Result<String, CmdError>;

#[derive(Default)]
struct MaskedReads {
    next: i64,
    waiting: FxHashMap<i64, oneshot::Sender<Secret>>,
}

fn take_reply(ed: &mut Editor, id: i64) -> Option<oneshot::Sender<Secret>> {
    ed.ext.get_mut::<MaskedReads>()?.waiting.remove(&id)
}

async fn read_masked(core: &AsyncCx, label: String, cancel: CancelToken) -> Secret {
    cancel.check()?;
    let (reply, answer) = oneshot::channel();
    let (id, call) = core.update(|cx| {
        let ed = cx.editor();
        let reads = ed.ext.get_or_default::<MaskedReads>();
        reads.next += 1;
        let id = reads.next;
        let call = masked_call(ed, id, &label)?;
        ed.ext.get_or_default::<MaskedReads>().waiting.insert(id, reply);
        Ok::<_, CmdError>((id, call))
    })??;
    dispatch::dispatch(core, call);
    // Dispatch polls inline. A sender left after the first poll means the command was refused.
    if core.update(|cx| take_reply(cx.editor(), id))?.is_some() {
        return Err(CmdError::Cancelled);
    }
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(CmdError::Cancelled),
        secret = answer => secret.unwrap_or(Err(CmdError::Cancelled)),
    }
}

fn masked_call(ed: &Editor, id: i64, label: &str) -> Result<ResolvedCall, CmdError> {
    let command = ed
        .reg
        .commands
        .id(READ_MASKED)
        .ok_or_else(|| CmdError::user("the masked read is not registered"))?;
    let window = focused_window(ed).ok_or_else(|| CmdError::user("No window to ask the user in"))?;
    let args = Args(
        [ArgValue::Text(Arc::from(label)), ArgValue::Number(id)]
            .into_iter()
            .collect(),
    );
    Ok(invocation(
        command,
        InvokeOrigin::Lua,
        Some(args),
        Prefix::None,
        window,
    ))
}

fn masked_command(core: AsyncCx, inv: Invocation, args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let (Some(ArgValue::Text(label)), Some(ArgValue::Number(id))) = (args.get(0), args.get(1)) else {
            return Err(CmdError::user(
                "askpass.read_masked serves ned-api's askpass only",
            ));
        };
        // Take the sender before the first await or read_masked will treat the command as refused.
        let Some(mut reply) = core.update(|cx| take_reply(cx.editor(), *id))? else {
            return Ok(());
        };
        let stop = inv.cancel.child();
        let asker = Asker {
            cancel: stop.clone(),
            ..Asker::of(&inv)
        };
        // Keep the keyboard until the prompt closes, even if the client disconnects.
        let _input = core.update(ned_core::session::restore::startup_askpass)?;
        let mut read = pin!(read_secret(&core, asker, label));
        tokio::select! {
            secret = &mut read => {
                let _ = reply.send(secret);
            }
            () = reply.closed() => {
                stop.cancel();
                // The prompt closes as its read ends.
                let _ = read.await;
            }
        }
        Ok(())
    })
}

/// Masked input must leave no history or snapshot of the secret.
async fn read_secret(core: &AsyncCx, asker: Asker, label: &str) -> Result<String, CmdError> {
    let spec = ArgSpec::Text {
        prompt: Arc::from(label),
        history: Some(Arc::from(history::NONE)),
        initial: Initial::Masked,
    };
    match prompt::ask_in_echo_area(core, asker, &spec).await? {
        ArgValue::Text(secret) => Ok(secret.to_string()),
        _ => Ok(String::new()),
    }
}

fn label_of(prompt: &str) -> String {
    format!("{} ", prompt.trim_end())
}

/// `ssh` retries immediately after a refusal. A new `ssh` gets a new PID.
const REFUSED_FOR: Duration = Duration::from_secs(10);

#[derive(Default)]
struct Refused(FxHashMap<u32, Instant>);

/// Each retry restarts the refusal interval.
fn refused_lately(core: &AsyncCx, pid: u32, refusing: bool) -> bool {
    core.update(|cx| {
        let now = cx.services().clock.now();
        let refused = &mut cx.editor().ext.get_or_default::<Refused>().0;
        refused.retain(|_, at| now.saturating_duration_since(*at) < REFUSED_FOR);
        if refusing || refused.contains_key(&pid) {
            refused.insert(pid, now).is_some()
        } else {
            false
        }
    })
    .unwrap_or(false)
}

/// A tracked Git job shares one refusal across all its SSH processes.
fn retry_refused(core: &AsyncCx, asker: Option<u32>, git: Option<&CancelToken>) -> bool {
    match git {
        Some(job) => job.is_cancelled(),
        None => asker.is_some_and(|pid| refused_lately(core, pid, false)),
    }
}

fn read(cx: MethodCx, params: AskpassParams) -> BoxFuture<'static, Result<PromptAnswer, RpcError>> {
    Box::pin(async move {
        let kind = match params.kind.as_deref() {
            None => Kind::guess(&params.prompt),
            Some(name) => Kind::parse(name)
                .ok_or_else(|| RpcError::invalid_params(format!("no askpass kind {name}")))?,
        };
        let label = label_of(&params.prompt);
        let cancel = cx.cancel.clone();
        let asker = params.asker;
        prompting(&cx.core, cx.caller.id, move |core| {
            Box::pin(async move {
                let git = match asker {
                    Some(pid) => core.services().jobs.asking_git(pid).await,
                    None => None,
                };
                if retry_refused(&core, asker, git.as_ref()) {
                    return Err(unanswered(&CmdError::Quit));
                }
                let _input = (kind != Kind::Password)
                    .then(|| core.update(ned_core::session::restore::startup_askpass))
                    .transpose()
                    .map_err(|err| failure(&err))?;
                let answer = match kind {
                    Kind::Password => read_masked(&core, label, cancel).await,
                    Kind::YesNo => ask_yes_no(&core, label, cancel).await?,
                    Kind::Text => ask_text(&core, label, cancel).await?,
                };
                let refused = matches!(answer, Err(CmdError::Quit | CmdError::Cancelled))
                    || (kind == Kind::YesNo && matches!(answer.as_deref(), Ok("no")));
                if refused && let Some(git) = git {
                    git.cancel();
                } else if let (Some(pid), Err(CmdError::Quit | CmdError::Cancelled)) = (asker, &answer) {
                    refused_lately(&core, pid, true);
                }
                answer
                    .map(|answer| PromptAnswer { answer })
                    .map_err(|e| unanswered(&e))
            })
        })
        .await?
    })
}

/// Typing meant for another window must never accept an SSH host key.
async fn ask_yes_no(core: &AsyncCx, label: String, cancel: CancelToken) -> Result<Secret, RpcError> {
    Ok(choice::trusts(core, asker(core, cancel)?, &label)
        .await
        .map(|yes| if yes { "yes" } else { "no" }.to_owned()))
}

async fn ask_text(core: &AsyncCx, label: String, cancel: CancelToken) -> Result<Secret, RpcError> {
    Ok(prompt::ask(core, asker(core, cancel)?, &text_spec(label), None)
        .await
        .map(|answer| match answer {
            ArgValue::Text(text) => text.to_string(),
            _ => String::new(),
        }))
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let mut command = CommandDef::at(
        StaticPlace::Internal,
        READ_MASKED,
        "Read a password a program asked for through ned-api (askpass; internal).",
        Handler::Async(masked_command),
    );
    command.flags |= CmdFlags::NO_REPEAT | CmdFlags::NO_HISTORY;
    reg.command(command)?;
    reg.api_method(typed::<AskpassRead>(Exec::Task, false, Policy::Deny, read));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ned_app::headless::{Harness, HarnessOpts};

    fn start_read(h: &mut Harness, cancel: CancelToken) -> oneshot::Receiver<Secret> {
        h.update(|cx| {
            // The harness links ned-api separately. Use this test crate's handler so it
            // looks up the same MaskedReads type that read_masked puts in the editor.
            let commands = &mut cx.editor().reg.commands;
            let id = commands.id(READ_MASKED).expect("masked read");
            commands.get_mut(id).expect("command").handler = Handler::Async(masked_command);
        });
        let (done, result) = oneshot::channel();
        h.run("askpass", move |core| async move {
            let _ = done.send(read_masked(&core, "Password: ".into(), cancel).await);
        });
        h.settle();
        assert!(h.screen().contains("\nPassword\n"), "{}", h.screen());
        result
    }

    fn check_closed(h: &mut Harness) {
        h.update(|cx| {
            let reads = cx.editor().ext.get::<MaskedReads>().expect("read registered");
            assert_eq!(reads.next, 1);
            assert!(reads.waiting.is_empty());
        });
        assert!(!h.screen().contains("Password"));
    }

    #[test]
    fn typing_does_not_accept_a_host_key() {
        let mut h = Harness::new(HarnessOpts::default()).expect("editor");
        h.settle();
        let (done, mut result) = oneshot::channel();
        h.run("askpass", move |core| async move {
            let label = "Are you sure you want to continue connecting (yes/no)? ".into();
            let _ = done.send(ask_yes_no(&core, label, CancelToken::detached()).await);
        });
        for key in ["y", "SPC", "Y", "RET"] {
            h.settle();
            h.keys(key).settle();
            assert!(
                h.screen().contains("continue connecting"),
                "{key}: {}",
                h.screen()
            );
        }
        assert!(result.try_recv().is_err(), "no answer yet");
        h.keys("M-y").settle();
        assert!(matches!(result.try_recv(), Ok(Ok(Ok(answer))) if answer == "yes"));
    }

    #[test]
    fn a_prefix_pending_as_the_prompt_opens_takes_no_character_of_the_password() {
        let mut h = Harness::new(HarnessOpts::default()).expect("editor");
        h.settle();
        let display = ned_core::redisplay::DisplayUpdate::default();
        h.update(|cx| {
            let ed = cx.editor();
            let (_, view) = focused_window(ed).expect("selected view");
            let b = ed.views[view].buffer;
            display.begin(ed.buffers.get_mut(b).expect("selected buffer"));
        });
        h.keys("C-x");
        let mut result = start_read(&mut h, CancelToken::detached());
        h.type_text("qsecret");
        assert_eq!(h.buffer("Minibuf-1"), "Password: *******");
        h.keys("RET");
        assert!(matches!(result.try_recv(), Ok(Ok(secret)) if secret == "qsecret"));
        check_closed(&mut h);
        let log = h.buffer("Messages");
        assert!(
            !log.contains("C-x q"),
            "no typed character reaches Messages: {log}"
        );
    }

    #[test]
    fn the_prompt_says_what_it_asks_for() {
        for (prompt, expected) in [
            ("Password for 'https://u@host': ", Kind::Password),
            ("Enter passphrase for key '/h/.ssh/id_ed25519': ", Kind::Password),
            ("Username for 'https://host': ", Kind::Text),
            ("Username for 'https://shopping.example.com': ", Kind::Text),
            ("Username for 'https://token.example.com': ", Kind::Text),
            ("Username for 'https://fingerprint.example': ", Kind::Text),
            ("Password for 'https://fingerprint.example': ", Kind::Password),
            ("Trust 'host' (yes/no)?", Kind::YesNo),
            (
                "The authenticity of host 'host' can't be established. Continue (yes/no)?",
                Kind::YesNo,
            ),
            ("Enter PIN for 'PIV card': ", Kind::Password),
            ("u@host's password: ", Kind::Password),
            (
                "Are you sure you want to continue connecting (yes/no/[fingerprint])? ",
                Kind::YesNo,
            ),
        ] {
            assert_eq!(Kind::guess(prompt), expected, "{prompt}");
        }
    }

    #[test]
    fn a_tracked_job_does_not_inherit_an_earlier_process_refusal() {
        let mut h = ned_app::headless::Harness::new(Default::default()).unwrap();
        h.run("askpass retry", |core| async move {
            refused_lately(&core, 7, true);
            assert!(retry_refused(&core, Some(7), None));
            let job = CancelToken::detached();
            assert!(!retry_refused(&core, Some(7), Some(&job)));
            job.cancel();
            assert!(retry_refused(&core, Some(8), Some(&job)));
        })
        .unwrap();
    }
}
