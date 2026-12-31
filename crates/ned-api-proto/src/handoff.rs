// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! `ned` and a second `ned-editor` ask the running server for a frame before opening files.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use ned_base::{ErrorKind, Kinded};
use ned_platform::autostart::{START_LIMIT, other_start_limit};
use ned_platform::ipc::Endpoint;
use ned_rpc::{CloseReason, PeerError};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::client::{Client, ClientError};
use crate::errors::exit;
use crate::frame::{ACTIVATION_VARIABLES, DISPLAY_VARIABLES, FrameNewParams, FrameNewResult};
use crate::methods::{
    Empty, FileOpen, FileOpenParams, FrameNew, Method, NotUnicode, ServerDetails, absolute_named_path,
    wire_path,
};

const RETRY: Duration = Duration::from_millis(100);

/// The launcher's private handshake with a new editor, outside the public method catalogue.
pub struct Startup;

impl Method for Startup {
    const NAME: &'static str = "$/startup";
    const DOC: &'static str = "Checks which editor started and whether it opened its files.";
    type Params = Empty;
    type Result = StartupAck;
}

/// The launcher's restart handshake carries only the display. It can never open a window.
pub struct RestartDisplay;

impl Method for RestartDisplay {
    const NAME: &'static str = "$/restart_display";
    const DOC: &'static str = "Restarts a windowless server on the caller's display.";
    type Params = BTreeMap<String, String>;
    type Result = Empty;
}

/// The listener can start earlier. This reply waits for all command-line visits.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema)]
pub struct StartupAck {
    /// The responding process, which may have won a race with the child.
    pub pid: u32,
    /// Whether every command-line visit succeeded.
    pub files_ok: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub path: PathBuf,
    /// Its 0-based line (`+LINE` counts from 1).
    pub line: Option<u32>,
    /// Its 0-based column (`:COL` counts from 1).
    pub col: Option<u32>,
}

fn from_one(n: u32) -> u32 {
    n.saturating_sub(1)
}

impl Target {
    pub fn open(&self, focus: Option<bool>, wait: bool) -> Result<FileOpenParams, NotUnicode> {
        Ok(FileOpenParams {
            path_location: Some(true),
            path: wire_path(&self.path)?,
            line: self.line,
            col: self.col,
            focus,
            window: None,
            frame: None,
            wait: Some(wait),
        })
    }
}

/// The 0-based line and column of a `+LINE[:COL]` argument without its `+` (`spec`, counted from 1);
/// `None` if malformed. Each part takes only ASCII digits, so `++3` and `+3:+7` are file names.
pub fn position(spec: &str) -> Option<(u32, Option<u32>)> {
    let (line, col) = spec.split_once(':').map_or((spec, None), |(l, c)| (l, Some(c)));
    let col = match col {
        Some(col) => Some(number(col)?),
        None => None,
    };
    Some((from_one(number(line)?), col.map(from_one)))
}

fn number(digits: &str) -> Option<u32> {
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

pub fn targets(args: &[OsString]) -> Option<Vec<Target>> {
    targets_in(args, std::env::current_dir().ok().as_deref())
}

fn targets_in(args: &[OsString], cwd: Option<&Path>) -> Option<Vec<Target>> {
    let mut targets = Vec::new();
    let mut at: Option<(u32, Option<u32>)> = None;
    let mut literal = false;
    for arg in args {
        let text = arg.to_string_lossy();
        if !literal && text == "--" {
            literal = true;
            continue;
        }
        if !literal && let Some(spec) = text.strip_prefix('+') {
            if at.replace(position(spec)?).is_some() {
                return None;
            }
            continue;
        }
        if !literal && text.starts_with('-') {
            return None;
        }
        let path = Path::new(arg);
        let base = if ned_platform::fs::ssh::is_absolute(path) {
            Path::new("")
        } else {
            cwd?
        };
        targets.push(Target {
            path: absolute_named_path(path, base),
            line: at.map(|(line, _)| line),
            col: at.and_then(|(_, col)| col),
        });
        at = None;
    }
    (at.is_none() && !targets.is_empty()).then_some(targets)
}

/// Use absolute paths so `ned-editor` cannot read them as options or positions.
pub fn gui_args(files: &[Target]) -> Vec<OsString> {
    let mut args = Vec::new();
    for target in files {
        if let Some(line) = target.line {
            let col = target.col.map(|col| format!(":{}", col + 1)).unwrap_or_default();
            args.push(format!("+{}{col}", line + 1).into());
        }
        args.push(target.path.clone().into_os_string());
    }
    args
}

pub fn request(
    env: impl Fn(&str) -> Option<String>,
    cwd: Option<&Path>,
) -> Result<FrameNewParams, NotUnicode> {
    let display: BTreeMap<String, String> = DISPLAY_VARIABLES
        .iter()
        .filter_map(|name| Some(((*name).to_owned(), env(name).filter(|v| !v.is_empty())?)))
        .collect();
    let activation_token = ACTIVATION_VARIABLES
        .iter()
        .find_map(|name| env(name).filter(|v| !v.is_empty()));
    Ok(FrameNewParams {
        cwd: cwd.map(wire_path).transpose()?,
        display,
        activation_token,
        ..FrameNewParams::default()
    })
}

pub fn says_yes(answer: &str) -> bool {
    matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

pub fn restart_question(who: &str, reason: &str) -> String {
    format!(
        "{who}: the server has no display ({}). Restart it on this display? (y or n) ",
        reason.trim_end_matches('.')
    )
}

pub fn offer_restart(who: &str, reason: &str) -> bool {
    let stdin = std::io::stdin();
    if !stdin.is_terminal() {
        eprintln!("{who}: the server has no display ({reason}): `ned -c` on a terminal offers to restart it");
        return false;
    }
    eprint!("{}", restart_question(who, reason));
    let _ = std::io::stderr().flush();
    let mut answer = String::new();
    stdin.lock().read_line(&mut answer).is_ok() && says_yes(&answer)
}

#[derive(Debug)]
pub enum Asked {
    Answer(FrameNewResult),
    /// The caller may not open frames (an agent's `ned FILE`): the frames stay as they are.
    Refused,
    /// The restart failed or the server did not come back (already reported).
    Lost,
}

async fn frame(
    client: Client,
    endpoint: &Endpoint,
    asked: FrameNewParams,
    who: &str,
) -> Result<(Option<Client>, Asked), ClientError> {
    let if_none = asked.if_none;
    // Without a directory the server would run the command in the selected buffer's directory.
    let cwd = match ned_platform::dirs::launch_dir() {
        Ok(dir) => Some(dir),
        Err(err) if asked.terminal.is_some() => return Err(ClientError::WorkingDirectory(err)),
        Err(_) => None,
    };
    let own = request(|name| std::env::var(name).ok(), cwd.as_deref())?;
    let params = FrameNewParams {
        cwd: own.cwd,
        display: own.display,
        activation_token: own.activation_token,
        ..asked
    };
    let answer = match client.request::<FrameNew>(&params).await {
        Ok(answer) => answer,
        Err(err) if if_none && refused(&err) => return Ok((Some(client), Asked::Refused)),
        Err(err) => return Err(err),
    };
    if answer.status != "no_display" {
        return Ok((Some(client), Asked::Answer(answer)));
    }
    if !offer_restart(who, answer.reason.as_deref().unwrap_or_default()) {
        if !std::io::stdin().is_terminal()
            && (params.display.contains_key("DISPLAY") || params.display.contains_key("WAYLAND_DISPLAY"))
        {
            use ned_platform::notify::{self, Note, Urgency};
            // A launcher cannot confirm stopping work in the parked editor.
            let _ = notify::show(&Note::new(
                "ned has no display",
                "Run ned -c in a terminal to restart the server on this display.",
                Urgency::Normal,
            ));
            return Ok((None, Asked::Lost));
        }
        return Ok((Some(client), Asked::Answer(answer)));
    }
    restart_frame(client, endpoint, params, who, &mut std::io::stderr()).await
}

fn disconnected(err: &ClientError) -> bool {
    matches!(
        err,
        ClientError::NotRunning(_)
            | ClientError::Io(_)
            | ClientError::Peer(PeerError::Closed(CloseReason::Eof | CloseReason::Io { .. }))
    )
}

/// The old server can still answer while shutting down. Probe its display without opening a frame.
async fn on_display(endpoint: &Endpoint) -> Result<Option<Client>, ClientError> {
    tokio::time::sleep(RETRY).await;
    let client = Client::connect_as_caller(endpoint).await?;
    let info = client.request::<ServerDetails>(&Empty {}).await?;
    if info.no_display.is_some() {
        client.close();
        return Ok(None);
    }
    Ok(Some(client))
}

/// Wait for the restart decision even during a long restore. Only a probe or an
/// explicit no-display answer is safe to retry.
/// Reconnect by endpoint. A restart keeps the PID on Unix but starts a new process on Windows.
async fn restart_frame(
    client: Client,
    endpoint: &Endpoint,
    params: FrameNewParams,
    who: &str,
    stderr: &mut impl Write,
) -> Result<(Option<Client>, Asked), ClientError> {
    let answer = loop {
        let reply = {
            let mut request = std::pin::pin!(client.request::<RestartDisplay>(&params.display));
            match tokio::time::timeout(Duration::from_millis(200), request.as_mut()).await {
                Ok(answer) => answer,
                Err(_) => {
                    let _ = writeln!(stderr, "{who}: Waiting for the server to restart…");
                    request.await
                }
            }
        };
        // The server refused to stop work that began after the last question.
        if !matches!(&reply, Err(err) if err.remote().is_some_and(|e| e.kind() == ErrorKind::Conflict)) {
            break reply;
        }
        let fresh = client.request::<FrameNew>(&params).await?;
        if fresh.status != "no_display" || !offer_restart(who, fresh.reason.as_deref().unwrap_or_default()) {
            return Ok((Some(client), Asked::Answer(fresh)));
        }
    };
    match answer {
        Err(err) if err.remote().is_some() => {
            let suffix = if err.kind() == ErrorKind::Internal {
                ""
            } else {
                " (the running server keeps its windows)"
            };
            let _ = writeln!(stderr, "{who}: {err}{suffix}");
            return Ok((None, Asked::Lost));
        }
        Err(err) if !disconnected(&err) => return Err(err),
        // The server can close the socket before its reply reaches us.
        _ => {}
    }
    client.close();
    let deadline = tokio::time::Instant::now() + other_start_limit();
    loop {
        let Ok(ready) = tokio::time::timeout_at(deadline, on_display(endpoint)).await else {
            let _ = writeln!(stderr, "{who}: the server did not come back on this display");
            return Ok((None, Asked::Lost));
        };
        let client = match ready {
            Ok(Some(client)) => client,
            Ok(None) => continue,
            Err(err) if disconnected(&err) => continue,
            Err(err) => return Err(err),
        };
        let Some(answer) = request_window(&client, &params, who, stderr).await? else {
            return Ok((None, Asked::Lost));
        };
        if answer.status != "no_display" {
            return Ok((Some(client), Asked::Answer(answer)));
        }
        client.close();
    }
}

async fn request_window(
    client: &Client,
    params: &FrameNewParams,
    who: &str,
    stderr: &mut impl Write,
) -> Result<Option<FrameNewResult>, ClientError> {
    let result = tokio::time::timeout(START_LIMIT, client.request::<FrameNew>(params)).await;
    match result {
        Ok(answer) => answer.map(Some),
        Err(_) => {
            // Dropping the pending request queues its cancel. Drain it before the runtime ends.
            client.close();
            let _ = writeln!(
                stderr,
                "{who}: the window request timed out. Its outcome is unknown."
            );
            client.closed().await;
            Ok(None)
        }
    }
}

fn refused(err: &ClientError) -> bool {
    err.remote()
        .is_some_and(|remote| remote.kind() == ErrorKind::PermissionDenied)
}

/// A batch keeps going after a bad file. Cancellation or a lost connection ends it.
async fn open_files(
    client: &Client,
    files: Vec<FileOpenParams>,
    documents: &[PathBuf],
    frame: Option<u64>,
) -> Result<(), ClientError> {
    let paths = documents.iter().map(|path| {
        wire_path(path).map(|path| FileOpenParams {
            path,
            wait: Some(false),
            ..FileOpenParams::default()
        })
    });
    let mut first_error = None;
    let mut batch = files.into_iter().map(Ok).chain(paths).peekable();
    while let Some(file) = batch.next() {
        let mut file = match file {
            Ok(file) => file,
            Err(err) => {
                first_error.get_or_insert(ClientError::Path(err));
                continue;
            }
        };
        // Showing the next file in the same window cancels a pending jump.
        if batch.peek().is_some()
            && (file.line.is_some()
                || file.path_location == Some(true) && ned_base::FileLocation::split(&file.path).is_some())
        {
            file.wait = Some(true);
        }
        if let Err(err) = client
            .request::<FileOpen>(&FileOpenParams { frame, ..file })
            .await
        {
            if err.remote().is_none() || matches!(err.kind(), ErrorKind::Cancelled | ErrorKind::Quit) {
                return Err(err);
            }
            first_error.get_or_insert(err);
        }
    }
    first_error.map_or(Ok(()), Err)
}

/// `None` means no server answered at `endpoint`.
pub fn show(
    endpoint: &Endpoint,
    files: &[Target],
    documents: &[PathBuf],
    if_none: bool,
    who: &str,
) -> Result<Option<Asked>, ClientError> {
    let asked = FrameNewParams {
        if_none,
        ..FrameNewParams::default()
    };
    hand_off(endpoint, files, documents, asked, who)
}

pub fn show_frame(
    endpoint: &Endpoint,
    files: &[Target],
    asked: FrameNewParams,
    who: &str,
) -> Result<Option<Asked>, ClientError> {
    hand_off(endpoint, files, &[], asked, who)
}

fn hand_off(
    endpoint: &Endpoint,
    files: &[Target],
    documents: &[PathBuf],
    asked: FrameNewParams,
    who: &str,
) -> Result<Option<Asked>, ClientError> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(ClientError::Io)?;
    rt.block_on(async {
        let client = match Client::connect_as_caller(endpoint).await {
            Ok(client) => client,
            Err(ClientError::NotRunning(_)) => return Ok(None),
            Err(err) => return Err(err),
        };
        // Check paths before opening a window.
        let files = files
            .iter()
            .map(|file| file.open(Some(true), false))
            .collect::<Result<Vec<_>, _>>()?;
        let if_none = asked.if_none;
        let (client, outcome) = frame(client, endpoint, asked, who).await?;
        if let Some(client) = &client
            && reported(&outcome, if_none) == exit::OK
        {
            let frame = match &outcome {
                Asked::Answer(answer) => answer.frame,
                Asked::Refused | Asked::Lost => None,
            };
            open_files(client, files, documents, frame).await?;
        }
        Ok(Some(outcome))
    })
}

/// A parked frame can accept `ned FILE` without a display, but `ned -c` needs a window.
pub fn reported(asked: &Asked, if_none: bool) -> i32 {
    match asked {
        Asked::Answer(answer) if answer.status == "no_display" && !if_none => exit::FAILED,
        Asked::Answer(_) | Asked::Refused => exit::OK,
        Asked::Lost => exit::FAILED,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<OsString> {
        list.iter().map(OsString::from).collect()
    }

    fn abs(name: &str) -> String {
        let root = if ned_platform::RUNNING_ON_WINDOWS {
            "C:"
        } else {
            ""
        };
        format!("{root}/{name}")
    }

    #[test]
    fn files_take_the_line_before_them() {
        let found = targets(&args(&[&abs("a"), "+3:7", &abs("b"), &abs("c")])).expect("files");
        assert_eq!(found.len(), 3);
        assert_eq!((found[0].line, found[0].col), (None, None));
        assert_eq!(
            (found[1].line, found[1].col),
            (Some(2), Some(6)),
            "`+3:7` is the protocol's 0-based line 2, column 6"
        );
        assert_eq!(found[1].path, PathBuf::from(abs("b")));
        assert_eq!(found[2].line, None);
    }

    #[test]
    fn a_double_dash_makes_the_remaining_file_names_literal() {
        let files = targets(&args(&["--", "-x.txt", "+10"])).unwrap();
        assert!(files[0].path.ends_with("-x.txt"));
        assert!(files[1].path.ends_with("+10"));
    }

    #[test]
    fn options_and_malformed_lines_are_no_files() {
        for words in [
            &["+2", "+3", "/a"][..],
            &["/a", "+2"],
            &["-Q"],
            &["/a", "--render", "x"],
            &[],
            &["+x", "/a"],
            &["++3", "/a"],
            &["+3:+7", "/a"],
        ] {
            assert!(targets(&args(words)).is_none(), "{words:?}");
        }
    }

    #[test]
    fn a_drive_relative_file_uses_the_launch_directory_on_its_drive() {
        if !ned_platform::RUNNING_ON_WINDOWS {
            return;
        }
        let cwd = Path::new("C:/work/sub");
        let files = targets_in(&args(&["c:../notes.txt:3"]), Some(cwd)).unwrap();
        assert_eq!(files[0].path, Path::new("C:/work/notes.txt:3"));
    }

    #[test]
    fn a_one_letter_filename_keeps_its_directory_before_a_line_and_column() {
        let cwd = std::env::current_dir().expect("working directory");
        let mut path = ned_platform::path::into_shown(cwd.join("x"));
        path.as_mut_os_string().push(":2:3");
        for name in [OsString::from("x:2:3"), path.clone().into_os_string()] {
            assert_eq!(targets(&[name]).expect("one file")[0].path, path);
        }
    }

    #[test]
    fn an_explicit_position_keeps_filename_resolution_in_the_handoff() {
        let given = args(&["+3", &abs("main.cpp:10")]);
        let files = targets(&given).expect("file");
        assert_eq!(gui_args(&files), given);
        let open = files[0].open(Some(true), false).expect("a Unicode name");
        assert_eq!(open.path_location, Some(true));
        assert_eq!(open.line, Some(2));
    }

    #[test]
    fn without_a_working_directory_only_absolute_targets_can_be_sent() {
        assert!(targets_in(&args(&["relative"]), None).is_none());
        let file = abs("src/file");
        assert_eq!(
            targets_in(&args(&[&file]), None).unwrap()[0].path,
            PathBuf::from(file)
        );
    }

    #[test]
    fn a_request_prefers_wayland_activation_and_skips_empty_display_variables() {
        for (wayland, expected) in [(None, "x11"), (Some("wl"), "wl")] {
            let env = |name: &str| match name {
                "WAYLAND_DISPLAY" => Some("wayland-1".to_owned()),
                "DISPLAY" => Some(String::new()),
                "XDG_ACTIVATION_TOKEN" => wayland.map(str::to_owned),
                "DESKTOP_STARTUP_ID" => Some("x11".to_owned()),
                _ => None,
            };
            let params = request(env, Some(Path::new("/work"))).unwrap();
            assert_eq!(params.cwd.as_deref(), Some("/work"));
            assert_eq!(params.display.len(), 1);
            assert_eq!(params.display["WAYLAND_DISPLAY"], "wayland-1");
            assert_eq!(params.activation_token.as_deref(), Some(expected));
        }
    }

    #[test]
    fn a_directory_that_cannot_be_sent_is_never_omitted() {
        let dir = ned_platform::test_tools::not_unicode(&abs("work"), "");
        assert!(request(|_| None, Some(Path::new(&dir))).is_err());
    }

    #[tokio::test]
    async fn a_lost_restart_reply_still_sends_the_command_once_and_reports_the_window_error() {
        use ned_platform::ipc::{Listener, instance};
        use serde_json::json;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let dir = ned_platform::test_tools::Scratch::with_prefix("frame").unwrap();
        let endpoint = instance::endpoint(&dir, "restart");
        let listener = Listener::bind(&endpoint).unwrap();
        let (client, mut old) = Client::test_pipe();
        let params = FrameNewParams {
            display: [("DISPLAY".into(), ":2".into())].into(),
            terminal: Some(vec!["probe".into()]),
            ..Default::default()
        };
        let mut output = Vec::new();
        let restart = restart_frame(client, &endpoint, params, "ned", &mut output);
        let answer = async {
            let mut line = String::new();
            BufReader::new(&mut old).read_line(&mut line).await.unwrap();
            let request: serde_json::Value = serde_json::from_str(&line).unwrap();
            assert_eq!(request["method"], RestartDisplay::NAME);
            assert_eq!(request["params"], json!({"DISPLAY":":2"}));
            drop(old);

            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            let mut lines = BufReader::new(read).lines();
            let mut ready = false;
            loop {
                let line = lines.next_line().await.unwrap().unwrap();
                let request: serde_json::Value = serde_json::from_str(&line).unwrap();
                let mut reply = json!({"jsonrpc":"2.0","id":request["id"]});
                match request["method"].as_str().unwrap() {
                    "initialize" => reply["result"] = json!(crate::methods::InitializeResult::default()),
                    "server.info" => {
                        ready = true;
                        reply["result"] = json!(crate::frame::ServerInfoResult::default());
                    }
                    "frame.new" if ready => {
                        assert_eq!(request["params"]["terminal"], json!(["probe"]));
                        reply["error"] = json!(ned_rpc::RpcError::new(ErrorKind::Io, "no surface"))
                    }
                    _ => panic!("unexpected request: {request}"),
                }
                write.write_all(format!("{reply}\n").as_bytes()).await.unwrap();
                if reply.get("error").is_some() {
                    return write;
                }
            }
        };
        let (result, _writer) =
            tokio::time::timeout(START_LIMIT * 2, async { tokio::join!(restart, answer) })
                .await
                .expect("the client finishes");
        assert_eq!(result.unwrap_err().remote().unwrap().message, "no surface");
    }

    #[tokio::test(start_paused = true)]
    async fn a_stalled_window_cancels_the_request_without_replaying_it() {
        use tokio::io::{AsyncBufReadExt, BufReader};

        let (client, server) = Client::test_pipe();
        let mut output = Vec::new();
        let params = FrameNewParams {
            terminal: Some(vec!["probe".into()]),
            ..Default::default()
        };
        let answer = request_window(&client, &params, "ned", &mut output);
        let mut lines = BufReader::new(server).lines();
        let result = tokio::time::timeout(START_LIMIT * 2, answer).await.unwrap();
        assert!(result.unwrap().is_none());
        assert!(String::from_utf8(output).unwrap().contains("outcome is unknown"));
        let request: serde_json::Value =
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        let cancel: serde_json::Value =
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(request["method"], "frame.new");
        assert_eq!(cancel["method"], "$/cancel_request");
        assert_eq!(cancel["params"]["id"], request["id"]);
        assert!(lines.next_line().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn open_with_continues_after_a_file_error_but_stops_on_quit() {
        use serde_json::json;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let paths = ["/bad", "/notes:2"].map(PathBuf::from);
        for (kind, cli) in [
            (ErrorKind::Io, false),
            (ErrorKind::Io, true),
            (ErrorKind::Quit, true),
            (ErrorKind::Cancelled, true),
        ] {
            let (client, server) = Client::test_pipe();
            let open = async {
                let result = if cli {
                    let files = paths
                        .iter()
                        .enumerate()
                        .map(|(i, path)| {
                            Target {
                                path: path.clone(),
                                line: (i == 0).then_some(99),
                                col: None,
                            }
                            .open(Some(true), false)
                            .unwrap()
                        })
                        .collect();
                    open_files(&client, files, &[], Some(7)).await
                } else {
                    open_files(&client, Vec::new(), &paths, Some(7)).await
                };
                client.close();
                result
            };
            let answer = async {
                let mut server = BufReader::new(server);
                let mut seen = Vec::new();
                let mut line = String::new();
                while server.read_line(&mut line).await.unwrap() != 0 {
                    let request: serde_json::Value = serde_json::from_str(&line).unwrap();
                    let params = &request["params"];
                    assert_eq!(params["frame"], 7);
                    assert_eq!(params["path_location"] == true, cli);
                    assert_eq!(params["wait"], cli && seen.is_empty());
                    seen.push(params["path"].as_str().unwrap().to_owned());
                    let mut reply = json!({"jsonrpc":"2.0", "id":request["id"]});
                    if seen.len() == 1 {
                        reply["error"] = json!(ned_rpc::RpcError::new(kind, "cannot open"));
                    } else {
                        reply["result"] = json!({"buffer":1});
                    }
                    server
                        .get_mut()
                        .write_all(format!("{reply}\n").as_bytes())
                        .await
                        .unwrap();
                    line.clear();
                }
                seen
            };
            let (result, seen) = tokio::join!(open, answer);
            assert_eq!(result.unwrap_err().kind(), kind);
            if kind == ErrorKind::Io {
                assert_eq!(seen, ["/bad", "/notes:2"]);
            } else {
                assert_eq!(seen, ["/bad"]);
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_restart_answered_after_a_long_restore_is_reported_as_the_server_answered() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let slow = START_LIMIT * 12;
        for refused in [true, false] {
            let (client, mut server) = Client::test_pipe();
            let mut output = Vec::new();
            let endpoint = Endpoint::named("unused");
            let started = tokio::time::Instant::now();
            let restart = restart_frame(client, &endpoint, FrameNewParams::default(), "ned", &mut output);
            let answer = async {
                let mut line = String::new();
                BufReader::new(&mut server).read_line(&mut line).await.unwrap();
                let request: serde_json::Value = serde_json::from_str(&line).unwrap();
                tokio::time::sleep(slow).await;
                let reply = if refused {
                    serde_json::json!({
                        "jsonrpc": "2.0", "id": request["id"],
                        "error": ned_rpc::RpcError::new(
                            ErrorKind::User,
                            "Save or close untitled documents before restarting",
                        )
                    })
                } else {
                    serde_json::json!({
                        "jsonrpc": "2.0", "id": request["id"],
                        "result": {}
                    })
                };
                server.write_all(format!("{reply}\n").as_bytes()).await.unwrap();
                server
            };
            let (result, _server) = tokio::join!(restart, answer);
            assert!(matches!(result, Ok((None, Asked::Lost))));
            let said = String::from_utf8(output).unwrap();
            if refused {
                assert!(
                    said.contains("Save or close untitled documents before restarting"),
                    "{said}"
                );
            } else {
                assert!(
                    started.elapsed() >= slow + other_start_limit(),
                    "the reconnect gets its whole limit after the answer"
                );
            }
        }
    }

    #[test]
    fn only_yes_restarts() {
        assert!(says_yes("y\n") && says_yes(" YES "));
        assert!(!says_yes("n") && !says_yes("") && !says_yes("yep"));
    }

    #[test]
    fn a_name_that_is_not_unicode_opens_no_other_file() {
        let name = ned_platform::test_tools::not_unicode(&abs("a"), "");
        let files = targets(std::slice::from_ref(&name)).expect("a file");
        assert!(files[0].open(Some(true), false).is_err());
        assert_eq!(
            gui_args(&files),
            [name],
            "an editor that starts takes it as it is"
        );
    }
}
