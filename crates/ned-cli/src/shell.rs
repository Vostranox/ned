// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use ned_api_proto::errors::exit;
use ned_api_proto::methods::{
    BufferCreate, BufferCreateParams, DirectoryGet, Empty, FileOpen, FileOpenParams, KillGet, KillNew,
    KillText, wire_path,
};
use serde::Serialize;

use crate::client::{Outcome, misuse, parse, write_text};
use crate::probe::{self, MAX_PARAMS, absolute};

/// Prefix command-like file names with `./` only in the first argument.
/// A leading `+LINE` already rules out a client command.
const FISH: &str = r#"# ned's shell functions: put `ned shell-init fish | source` in ~/.config/fish/config.fish.
function e --wraps ned --description 'Open files in ned: e [+LINE[:COL]] FILE…'
    if set -q argv[1]; and string match -rq '^[[:alpha:]][[:alnum:]_-]*$' -- "$argv[1]"
        set argv[1] "./$argv[1]"
    end
    command ned $argv
end
function cdn --description "Change to the directory of ned's selected window"
    set -l dir (command ned pwd); or return
    cd $dir
end
"#;

const POSIX: &str = r#"function e {
  if [[ ${1-} =~ ^[[:alpha:]][[:alnum:]_-]*$ ]]; then
    set -- "./$1" "${@:2}"
  fi
  command ned "$@"
}
function cdn {
  local dir
  dir=$(command ned pwd) || return
  cd -- "$dir"
}
"#;

pub fn run(command: &str, args: &[OsString], socket: Option<PathBuf>) -> i32 {
    let Ok(rt) = probe::runtime() else {
        eprintln!("ned: cannot start its runtime");
        return exit::FAILED;
    };
    rt.block_on(async move {
        let socket = socket.as_deref();
        let outcome = match command {
            "-" => stdin_buffer(args, socket).await,
            "cd" => cd(args, socket).await,
            "pwd" => pwd(args, socket).await,
            "yank" => yank(args, socket).await,
            _ => put(args, socket).await,
        };
        outcome.unwrap_or_else(|failure| failure.say("ned"))
    })
}

fn input_error(message: String) -> i32 {
    eprintln!("ned: {message}");
    exit::FAILED
}

fn oversized_input() -> i32 {
    input_error(format!(
        "{}. Redirect the output to a file and open it with `ned FILE`",
        probe::too_large("standard input")
    ))
}

/// Publish only after EOF. A user can save and bind a visible prefix without changing its revision.
fn read_stdin() -> Result<String, i32> {
    let bytes = probe::input_bytes(None)
        .map_err(input_error)?
        .ok_or_else(oversized_input)?;
    let text = String::from_utf8_lossy(&bytes);
    if matches!(text, std::borrow::Cow::Owned(_)) {
        eprintln!("ned: replaced invalid UTF-8 in standard input with �");
    }
    Ok(text.into_owned())
}

/// JSON escaping can push otherwise valid input over the request limit.
fn fitting<P: Serialize>(params: P) -> Result<P, i32> {
    match serde_json::to_vec(&params) {
        Ok(json) if json.len() <= MAX_PARAMS => Ok(params),
        _ => Err(oversized_input()),
    }
}

async fn stdin_buffer(args: &[OsString], socket: Option<&Path>) -> Outcome {
    let parsed = match parse(args, &["--title", "--mode"], &[]) {
        Ok(parsed) if parsed.positionals.is_empty() => parsed,
        Ok(_) => return misuse("- reads its text from standard input"),
        Err(err) => return misuse(&err),
    };
    let cwd = probe::working_directory()?;
    // On a headless login, report the missing editor even if the pipe is still open.
    let connected = if socket.is_none()
        && std::env::var_os(ned_api_proto::client::SOCKET_ENV).is_none()
        && !crate::server::has_display()
    {
        Some(probe::connect(socket).await?)
    } else {
        None
    };
    let params = read_stdin().and_then(|text| {
        fitting(BufferCreateParams {
            text,
            title: parsed.value("--title").map(str::to_owned),
            mode: parsed.value("--mode").map(str::to_owned),
            cwd,
        })
    });
    let params = match params {
        Ok(params) => params,
        Err(code) => return Ok(code),
    };
    let client = match connected {
        Some(client) => client,
        None => match crate::server::connect_or_start(socket, "ned").await {
            Ok(client) => client,
            Err(code) => return Ok(code),
        },
    };
    client.request::<BufferCreate>(&params).await?;
    Ok(exit::OK)
}

async fn cd(args: &[OsString], socket: Option<&Path>) -> Outcome {
    let dir = match args {
        [] => absolute(Path::new(".")),
        [dir] => absolute(Path::new(dir)),
        _ => return misuse("cd takes one directory"),
    };
    // A file would open as a file: `cd` only lists directories.
    if !dir.is_dir() {
        eprintln!("ned: {} is not a directory", dir.display());
        return Ok(exit::FAILED);
    }
    let params = FileOpenParams {
        path: wire_path(&dir)?,
        window: Some(String::from("same")),
        ..FileOpenParams::default()
    };
    let client = probe::connect(socket).await?;
    client.request::<FileOpen>(&params).await?;
    Ok(exit::OK)
}

async fn pwd(args: &[OsString], socket: Option<&Path>) -> Outcome {
    if !args.is_empty() {
        return misuse("pwd takes no arguments");
    }
    let client = probe::connect(socket).await?;
    let dir = client.request::<DirectoryGet>(&Empty {}).await?;
    println!("{}", dir.path);
    Ok(exit::OK)
}

async fn yank(args: &[OsString], socket: Option<&Path>) -> Outcome {
    if !args.is_empty() {
        return misuse("yank takes no arguments");
    }
    let client = probe::connect(socket).await?;
    let kill = client.request::<KillGet>(&Empty {}).await?;
    Ok(write_text(&mut std::io::stdout().lock(), &kill.text))
}

async fn put(args: &[OsString], socket: Option<&Path>) -> Outcome {
    if !args.is_empty() {
        return misuse("put reads its text from standard input");
    }
    let params = match read_stdin().and_then(|text| fitting(KillText { text })) {
        Ok(params) => params,
        Err(code) => return Ok(code),
    };
    let client = probe::connect(socket).await?;
    client.request::<KillNew>(&params).await?;
    Ok(exit::OK)
}

fn init_script(shell: &str) -> Option<String> {
    Some(match shell {
        "fish" => FISH.to_owned(),
        "bash" | "zsh" => {
            let unalias = if shell == "bash" {
                "unalias e 2>/dev/null || :\n"
            } else {
                ""
            };
            format!(
                "# ned's shell functions: put `eval \"$(ned shell-init {shell})\"` in ~/.{shell}rc.\n{unalias}{POSIX}"
            )
        }
        _ => return None,
    })
}

pub fn init(args: &[OsString]) -> i32 {
    let shell = match args {
        [shell] => shell.to_string_lossy(),
        _ => return crate::usage("shell-init takes a shell: fish, bash or zsh"),
    };
    match init_script(&shell) {
        Some(script) => {
            print!("{script}");
            exit::OK
        }
        None => crate::usage(&format!("no shell-init for {shell}: fish, bash or zsh")),
    }
}
