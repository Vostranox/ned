// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! `ned agent` treats numeric sessions as wire IDs unless `--name` forces a literal name.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use ned_api_proto::errors::exit;
use ned_api_proto::methods::{
    AgentCancel, AgentExplain, AgentGet, AgentList, AgentPrompt, AgentPromptParams, AgentRead,
    AgentReadParams, AgentReadResult, AgentRename, AgentRenameParams, AgentSendKeys, AgentSendKeysParams,
    AgentSessionRef, AgentStart, AgentStartParams, AgentTarget, AgentWait, AgentWaitParams, Empty, Method,
    absolute_path, wire_path,
};
use ned_rpc::RawJson;
use serde_json::Value as Json;

use crate::client::{self, Parsed};
use crate::probe;

const USAGE: &str = "\
Usage: ned [--socket PATH] agent COMMAND [ARG…]

TARGET is a session ID or name. Use --name NAME to treat a number as a name.

Commands:
  list                     List sessions by urgency
  get TARGET               Show session details
  start [KIND] [-- ARG…]   Start the agent with optional arguments
  prompt TARGET TEXT…      Send a prompt. Use - to read from standard input
  wait TARGET              Wait for idle, done, error or blocked
  read TARGET              Read terminal output or an ACP transcript
  send-keys TARGET KEY…    Send keystrokes to a terminal agent
  rename TARGET NAME       Rename the buffer. Use '' to restore automatic naming
  cancel TARGET            Interrupt the current turn or pending ACP request
  explain TARGET           Explain terminal agent detection

Start options:
  --cwd DIR                Start in DIR (default current directory)
  --placement PLACE        Choose window, popup, tab or hidden
  --no-wait                Return without waiting for the agent to be ready

Wait options:
  --wait                   Wait for a result after sending a prompt
  --until STATE            For wait or prompt --wait, stop at any given state
                           (repeatable, also accepts working and unknown)
  --timeout MS             Limit waiting for start, prompt or wait in
                           milliseconds. The agent can keep working

Read options:
  --source SOURCE          Choose recent (default), recent-unwrapped (join
                           soft wraps), visible or detection (terminal only)
  --lines N                Read the last N terminal rows or ACP lines for
                           either recent source (default 80)
  --text                   Print plain text instead of JSON";

fn parse(verb: &str, args: &[OsString]) -> Result<Parsed, String> {
    match verb {
        "list" => client::parse(args, &[], &[]),
        "start" => client::parse_with_rest(args, &["--cwd", "--placement", "--timeout"], &["--no-wait"]),
        "prompt" => client::parse(args, &["--name", "--until", "--timeout"], &["--wait"]),
        "wait" => client::parse(args, &["--name", "--until", "--timeout"], &[]),
        "read" => client::parse(args, &["--name", "--source", "--lines"], &["--text"]),
        _ => client::parse(args, &["--name"], &[]),
    }
}

fn session(word: &str) -> AgentSessionRef {
    word.parse::<u64>()
        .map_or_else(|_| AgentSessionRef::Name(word.to_owned()), AgentSessionRef::Wire)
}

fn number(parsed: &Parsed, name: &str) -> Result<Option<u64>, String> {
    parsed
        .value(name)
        .map(|v| v.parse::<u64>().map_err(|_| format!("{name} takes a number")))
        .transpose()
}

#[derive(Debug)]
enum RequestError {
    Usage(String),
    Input(String),
}

impl From<String> for RequestError {
    fn from(message: String) -> Self {
        Self::Usage(message)
    }
}

impl From<&str> for RequestError {
    fn from(message: &str) -> Self {
        Self::Usage(message.to_owned())
    }
}

fn call<M: Method>(params: &M::Params) -> Result<(&'static str, Json), RequestError> {
    let params = serde_json::to_value(params).map_err(|err| format!("{}: {err}", M::NAME))?;
    Ok((M::NAME, params))
}

fn until(parsed: &Parsed) -> Option<Vec<String>> {
    let until = parsed.all("--until");
    (!until.is_empty()).then_some(until)
}

fn request(verb: &str, parsed: &Parsed, cwd: &Path) -> Result<(&'static str, Json), RequestError> {
    let mut ops = parsed.positionals.clone();
    let literal = parsed.value("--name");
    if let Some(name) = literal {
        if parsed.all("--name").len() != 1 {
            return Err("--name selects one session".into());
        }
        ops.insert(0, name.to_owned());
    }
    let session = |word: &str| match literal {
        Some(name) => AgentSessionRef::Name(name.to_owned()),
        None => session(word),
    };
    let one = || match ops.as_slice() {
        [s] => Ok(AgentTarget { session: session(s) }),
        _ => Err(format!("agent {verb} takes one session")),
    };
    match verb {
        "list" if ops.is_empty() => call::<AgentList>(&Empty {}),
        "list" => Err("agent list takes no operand".into()),
        "get" => call::<AgentGet>(&one()?),
        "start" => {
            let kind = match ops.as_slice() {
                [] => None,
                [kind] => Some(kind.clone()),
                _ => return Err("agent start takes at most a kind".into()),
            };
            let dir = parsed
                .value("--cwd")
                .map_or_else(|| cwd.to_path_buf(), |d| absolute_path(Path::new(d), cwd));
            call::<AgentStart>(&AgentStartParams {
                kind,
                cwd: Some(wire_path(&dir).map_err(|err| err.to_string())?),
                args: parsed.rest.clone(),
                argv: Vec::new(),
                placement: parsed.value("--placement").map(str::to_owned),
                wait: Some(!parsed.has("--no-wait")),
                timeout_ms: number(parsed, "--timeout")?,
            })
        }
        "prompt" => {
            let [s, words @ ..] = ops.as_slice() else {
                return Err("agent prompt takes a session and a text".into());
            };
            let timeout_ms = number(parsed, "--timeout")?;
            let text = match words {
                [] => return Err("agent prompt takes a text".into()),
                [dash] if dash == "-" => probe::read_input(None).map_err(RequestError::Input)?,
                words => words.join(" "),
            };
            call::<AgentPrompt>(&AgentPromptParams {
                session: session(s),
                text,
                wait: parsed.has("--wait"),
                until: until(parsed),
                timeout_ms,
            })
        }
        "wait" => call::<AgentWait>(&AgentWaitParams {
            session: one()?.session,
            until: until(parsed),
            timeout_ms: number(parsed, "--timeout")?,
        }),
        "read" => call::<AgentRead>(&AgentReadParams {
            session: one()?.session,
            source: parsed.value("--source").map(str::to_owned),
            lines: number(parsed, "--lines")?
                .map(|n| u32::try_from(n).map_err(|_| "--lines takes a smaller number".to_owned()))
                .transpose()?,
        }),
        "send-keys" => {
            let [s, keys @ ..] = ops.as_slice() else {
                return Err("agent send-keys takes a session and keys".into());
            };
            if keys.is_empty() {
                return Err("agent send-keys takes keys".into());
            }
            call::<AgentSendKeys>(&AgentSendKeysParams {
                session: session(s),
                keys: keys.to_vec(),
            })
        }
        "rename" => {
            let [target, name] = ops.as_slice() else {
                return Err("agent rename takes a target and a name".into());
            };
            call::<AgentRename>(&AgentRenameParams {
                session: session(target),
                name: name.clone(),
            })
        }
        "cancel" => call::<AgentCancel>(&one()?),
        "explain" => call::<AgentExplain>(&one()?),
        other => Err(RequestError::Usage(format!("no agent command {other}"))),
    }
}

pub fn main(args: &[OsString], socket: Option<PathBuf>) -> i32 {
    let Some((verb, rest)) = args.split_first() else {
        return crate::usage("agent takes a command (see ned agent --help)");
    };
    let verb = verb.to_string_lossy().into_owned();
    if matches!(verb.as_str(), "-h" | "--help") {
        return crate::report(format_args!("{USAGE}\n"));
    }
    let parsed = match parse(&verb, rest) {
        Ok(parsed) => parsed,
        Err(err) => return crate::usage(&err),
    };
    let cwd = std::env::current_dir().unwrap_or_default();
    let (method, params) = match request(&verb, &parsed, &cwd) {
        Ok(request) => request,
        Err(RequestError::Usage(err)) => return crate::usage(&err),
        Err(RequestError::Input(err)) => {
            eprintln!("ned: {err}");
            return exit::FAILED;
        }
    };
    let text = verb == "read" && parsed.has("--text");
    match probe::call(method, &params, socket) {
        Ok(result) if text => print_text(&result),
        Ok(result) => crate::report(format_args!("{result}\n")),
        Err(code) => code,
    }
}

fn print_text(result: &RawJson) -> i32 {
    match result.decode::<AgentReadResult>() {
        Ok(read) => crate::report(format_args!("{}\n", read.text)),
        Err(err) => {
            eprintln!("ned: {err}");
            exit::FAILED
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::tests::args;

    fn asked(list: &[&str]) -> Result<(&'static str, Json), RequestError> {
        let args = args(list);
        let (verb, rest) = args.split_first().expect("a verb");
        let parsed = parse(&verb.to_string_lossy(), rest)?;
        request(&verb.to_string_lossy(), &parsed, Path::new("/work"))
    }

    #[test]
    fn help_fits_the_terminal_and_aligns_descriptions() {
        let problems = ned_api_proto::usage::misalignments(USAGE);
        assert!(problems.is_empty(), "{}", problems.join("\n"));
    }

    #[test]
    fn agent_options_select_the_requested_session_state_and_output() {
        let params = |args: &str| asked(&args.split_whitespace().collect::<Vec<_>>()).unwrap().1;
        let start = params("start codex --placement tab --no-wait -- --help");
        assert_eq!(start["placement"], "tab");
        assert_eq!(start["wait"], false);
        assert_eq!(start["args"], json!(["--help"]));
        let prompt = params("prompt 7 next --wait --until idle --until blocked --timeout 5000");
        assert_eq!(prompt["session"], 7);
        assert_eq!(prompt["wait"], true);
        assert_eq!(prompt["until"], json!(["idle", "blocked"]));
        assert_eq!(prompt["timeout_ms"], 5000);
        assert_eq!(
            params("read name --source recent-unwrapped --lines 8 --text"),
            json!({"session":"name","source":"recent-unwrapped","lines":8})
        );
        assert!(asked(&["read", "name", "--lines", "4294967296"]).is_err());
        assert!(asked(&["wait", "name", "--timeout", "-1"]).is_err());
    }

    #[test]
    fn literal_targets_and_escaped_operands() {
        assert_eq!(
            asked(&["get", "--name", "42"]).unwrap().1,
            json!({"session":"42"})
        );
        assert_eq!(
            asked(&["rename", "--name", "-x", "--", "--wait"]).unwrap().1,
            json!({"session":"-x","name":"--wait"})
        );
        assert_eq!(
            asked(&["rename", "--", "--wait", "-x"]).unwrap().1,
            json!({"session":"--wait","name":"-x"})
        );
    }
}
