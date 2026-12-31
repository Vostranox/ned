// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The thin client's side of the ned server. An explicit `--socket` requires a running server.
//! An agent's `ned FILE` can still open files when the server refuses a new frame.

use ned_platform::ipc::Endpoint;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::Path;

use ned_api_proto::client::{Client, ClientError, resolve_endpoint};
use ned_api_proto::errors::exit;
use ned_api_proto::frame::FrameNewParams;
use ned_api_proto::handoff::{self, Startup, StartupAck, Target, targets};
use ned_api_proto::methods::Empty;
use ned_platform::autostart;
use ned_platform::dirs::Dirs;

use crate::exec;
use crate::probe::Failure;

/// Wait for startup visits before sending anything that might replace them.
/// The flag says whether the answering editor received the files on its command line.
async fn start(args: &[OsString]) -> Result<(Client, bool), i32> {
    let (Ok(dirs), Some(endpoint)) = (Dirs::from_env(), ned_api_proto::client::endpoint(None)) else {
        eprintln!("ned: no runtime directory for the server's socket");
        return Err(exit::FAILED);
    };
    let started = autostart::start_and_wait(&exec::gui_binary(), args, &dirs, &endpoint).map_err(|err| {
        eprintln!("ned: {err}");
        exit::FAILED
    })?;
    let report = |err| Failure::from(err).say("ned");
    let client = Client::connect_as_caller(&endpoint).await.map_err(report)?;
    let received = match started {
        Some(pid) => delivered(pid, client.request::<Startup>(&Empty {}).await.map_err(report)?)?,
        None => false,
    };
    Ok((client, received))
}

fn desktop(has: impl Fn(&str) -> bool) -> bool {
    if ned_platform::RUNNING_ON_WINDOWS {
        return ned_platform::on_a_desktop();
    }
    if ned_platform::RUNNING_ON_MACOS {
        return !has("SSH_CONNECTION");
    }
    ["WAYLAND_DISPLAY", "WAYLAND_SOCKET", "DISPLAY"]
        .into_iter()
        .any(has)
}

pub(crate) fn has_display() -> bool {
    desktop(|name| std::env::var_os(name).is_some_and(|s| !s.is_empty()))
}

/// A running editor may have a display even if the calling shell does not.
/// Start with an ordinary window and send the edit or the completed input exactly once.
pub(crate) async fn connect_or_start(socket: Option<&Path>, who: &str) -> Result<Client, i32> {
    match crate::probe::connect(socket).await {
        Ok(client) => Ok(client),
        Err(Failure::NoInstance(Some(endpoint))) if may_start(socket, Some(&endpoint)) && has_display() => {
            start(&[]).await.map(|(client, _)| client)
        }
        Err(err) => Err(err.say(who)),
    }
}

/// Only a different process needs the files again. A failed visit in our child is final.
fn delivered(pid: u32, ack: StartupAck) -> Result<bool, i32> {
    if ack.pid != pid {
        Ok(false)
    } else if ack.files_ok {
        Ok(true)
    } else {
        Err(exit::FAILED)
    }
}

/// Only start a server if the first connection failed to find one. Never retry a failed restart.
pub fn open(files: &[Target], if_none: bool, socket: Option<&Path>) -> i32 {
    let asked = FrameNewParams {
        if_none,
        ..FrameNewParams::default()
    };
    open_frame(files, asked, socket)
}

/// Start headless for custom frames or terminals to avoid opening an extra window.
fn open_frame(files: &[Target], asked: FrameNewParams, socket: Option<&Path>) -> i32 {
    let if_none = asked.if_none;
    let plain = asked.options.is_empty() && asked.terminal.is_none();
    let endpoint = resolve_endpoint(socket.map(Endpoint::named).as_ref());
    let show = |asked| match endpoint.as_ref() {
        Some(endpoint) => handoff::show_frame(endpoint, files, asked, "ned"),
        None => Ok(None),
    };
    let mut shown = show(asked.clone());
    if matches!(shown, Ok(None)) {
        if !may_start(socket, endpoint.as_ref()) {
            return Failure::NoInstance(endpoint).report("ned");
        }
        let args = if plain {
            handoff::gui_args(files)
        } else {
            vec![OsString::from(autostart::CLIENT_FRAME)]
        };
        let rt = match crate::probe::runtime() {
            Ok(rt) => rt,
            Err(err) => return Failure::from(ClientError::Io(err)).report("ned"),
        };
        match rt.block_on(start(&args)) {
            Ok((_, true)) if plain => return exit::OK,
            Ok(_) => {}
            Err(code) => return code,
        }
        shown = show(asked);
    }
    match shown {
        Ok(Some(asked)) => handoff::reported(&asked, if_none),
        Ok(None) => {
            eprintln!("ned: the server started but does not answer");
            exit::FAILED
        }
        Err(err) => Failure::from(err).say("ned"),
    }
}

/// A new editor listens on the primary endpoint. It cannot replace a missing secondary.
fn may_start(socket: Option<&Path>, target: Option<&Endpoint>) -> bool {
    socket.is_none() && target == ned_api_proto::client::endpoint(None).as_ref()
}

#[derive(Debug, Default, PartialEq)]
struct CreateFrame {
    files: Vec<Target>,
    options: BTreeMap<String, String>,
    terminal: Option<Vec<String>>,
    name: Option<String>,
}

fn create_frame_args(args: &[OsString]) -> Result<CreateFrame, String> {
    let mut asked = CreateFrame::default();
    let mut files = Vec::new();
    let mut args = args.iter();
    let text = |arg: &OsString| {
        arg.to_str()
            .map(str::to_owned)
            .ok_or_else(|| "ned -c takes UTF-8 options".to_owned())
    };
    while let Some(arg) = args.next() {
        let Some(flag) = arg.to_str().filter(|a| a.starts_with('-')) else {
            files.push(arg.clone());
            continue;
        };
        let (flag, inline) = match flag.split_once('=') {
            Some((flag, value)) if flag.starts_with("--") => (flag, Some(value.to_owned())),
            _ => (flag, None),
        };
        let mut value = |message: &str| match &inline {
            Some(value) => Ok(value.clone()),
            None => text(args.next().ok_or_else(|| message.to_owned())?),
        };
        match flag {
            "--class" => {
                let class = value("--class takes a name")?;
                asked.options.insert("frame.class".to_owned(), class);
            }
            "--set" => {
                let setting = value("--set takes NAME=VALUE")?;
                let (name, value) = setting.split_once('=').ok_or("--set takes NAME=VALUE")?;
                asked.options.insert(name.to_owned(), value.to_owned());
            }
            "--name" => {
                let name = value("--name takes a name")?;
                if name.trim().is_empty() {
                    return Err("--name takes a nonempty name".to_owned());
                }
                asked.name = Some(name);
            }
            "--terminal" if inline.is_none() => asked.terminal = Some(Vec::new()),
            "--" if inline.is_none() => {
                let command = asked
                    .terminal
                    .as_mut()
                    .ok_or("ned -c takes a command (-- CMD…) after --terminal")?;
                *command = args.by_ref().map(text).collect::<Result<_, _>>()?;
            }
            _ => return Err(format!("ned -c: unknown option {}", arg.to_string_lossy())),
        }
    }
    if asked.name.is_some() && asked.terminal.is_none() {
        return Err("ned -c --name requires --terminal".to_owned());
    }
    if !files.is_empty() {
        if asked.terminal.is_some() {
            return Err("ned -c --terminal takes no files: its window shows the terminal".to_owned());
        }
        asked.files = targets(&files).ok_or("ned -c takes files ([+LINE[:COL]] FILE…)")?;
    }
    Ok(asked)
}

pub fn create_frame(args: &[OsString], socket: Option<&Path>) -> i32 {
    match create_frame_args(args) {
        Ok(asked) => open_frame(
            &asked.files,
            FrameNewParams {
                options: asked.options,
                terminal: asked.terminal,
                name: asked.name,
                ..FrameNewParams::default()
            },
            socket,
        ),
        Err(message) => crate::usage(&message),
    }
}

pub fn daemon(args: &[OsString]) -> i32 {
    let mut gui = vec![OsString::from("--daemon")];
    gui.extend(args.iter().cloned());
    exec::gui(&gui)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::args;

    #[test]
    fn only_the_child_can_confirm_or_fail_the_initial_visits() {
        let ack = |files_ok| StartupAck { pid: 7, files_ok };
        assert_eq!(delivered(7, ack(false)), Err(exit::FAILED));
        assert_eq!(delivered(7, ack(true)), Ok(true));
        assert_eq!(delivered(8, ack(false)), Ok(false));
        assert_eq!(delivered(8, ack(true)), Ok(false));
    }

    #[test]
    fn cold_edits_and_pipes_need_a_desktop() {
        if ned_platform::RUNNING_ON_WINDOWS {
            assert_eq!(desktop(|_| false), ned_platform::on_a_desktop());
            return;
        }
        assert_eq!(desktop(|_| false), ned_platform::RUNNING_ON_MACOS);
        assert!(!desktop(|name| name == "SSH_CONNECTION"));
        for display in ["WAYLAND_DISPLAY", "WAYLAND_SOCKET", "DISPLAY"] {
            assert!(desktop(|name| name == display));
        }
    }

    #[test]
    fn only_a_missing_implicit_primary_can_start_an_editor() {
        let primary = ned_api_proto::client::endpoint(None);
        assert!(may_start(None, primary.as_ref()));
        assert!(!may_start(None, Some(&Endpoint::named("secondary"))));
        assert!(!may_start(Some(Path::new("explicit")), primary.as_ref()));
    }

    #[test]
    fn files_and_a_terminal_exclude_each_other() {
        let files = create_frame_args(&args(&["--set", "frame.opacity=90", "+3", "/a"])).expect("valid");
        assert_eq!((files.files.len(), files.files[0].line), (1, Some(2)));
        assert!(create_frame_args(&args(&["--terminal", "/a"])).is_err());
        assert!(
            create_frame_args(&args(&["--", "htop"])).is_err(),
            "a command needs --terminal"
        );
        assert!(create_frame_args(&args(&["--set", "frame.opacity"])).is_err());
        assert!(create_frame_args(&args(&["--class"])).is_err());
        assert!(create_frame_args(&args(&["--name", "quake"])).is_err());
        assert!(create_frame_args(&args(&["--terminal", "--name="])).is_err());
        let joined = create_frame_args(&args(&["--class=com.local.quake", "--set=frame.opacity=70"]))
            .expect("an option joined to its value by `=`");
        assert_eq!(joined.options["frame.class"], "com.local.quake");
        assert_eq!(joined.options["frame.opacity"], "70");
        for unknown in [
            &["--clas=quake", "--terminal"][..],
            &["--window-padding-y=6", "/a"],
        ] {
            let refused = create_frame_args(&args(unknown)).err();
            assert_eq!(
                refused.as_deref(),
                Some(format!("ned -c: unknown option {}", unknown[0]).as_str()),
                "named, not taken for a file"
            );
        }
    }
}
