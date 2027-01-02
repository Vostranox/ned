// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Thin `ned` client. Keep GUI dependencies in `ned-editor` so Git and agent hooks start quickly.
//! `argv[0]` selects the `ned-edit` and `ned-askpass` helpers.

mod agent;
mod askpass;
mod client;
mod edit;
mod exec;
mod hook;
mod mcp;
mod probe;
mod propose;
mod register;
mod review;
mod server;
mod shell;

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use ned_api_proto::errors::exit;

const SKILL: &str = include_str!("../skill/SKILL.md");

const USAGE: &str = "\
Usage: ned [--socket PATH] [[+LINE[:COL]] FILE…]
       ned [--socket PATH] -c [WINDOW OPTION…] [[+LINE[:COL]] FILE…]
       ned [--socket PATH] -c [WINDOW OPTION…] --terminal [-- CMD…]
       ned [--socket PATH] --wait FILE
       ned --daemon
       ned --askpass PROMPT
       ned [--socket PATH] COMMAND [ARG…]

Arguments:
  FILE…                     Open the files in the running editor, or start it
                            showing them; a window opens when none is open
  FILE:N[:C] or FILE:N-M    Visit a line, a column, or a range of whole lines
  +LINE[:COL]               Put the next file's point at line LINE (and column
                            COL), counted from 1

Commands:
  open FILE…                Open the files in the running editor and print the
                            result as JSON; never starts it
  call METHOD [JSON|-]      Print a method's result. See ned call --help
  events                    Stream events as JSON lines; --since N sends those
                            after event N first, --name NAME (repeatable) only
                            those named NAME
  read PATH                 Print a buffer's text, unsaved changes included;
                            --lines A:B starts at line A and excludes B
                            (lines start at 0), --text prints plain text
  buffers [--modified]      List the buffers, or only the modified ones
  selection                 Print the focused window's selections
  diagnostics               Print the diagnostics; --path P only those of file
                            P, --severity S only those of S and worse
  locations [--title T]     Show `path:line[:col]: text` lines from standard
                            input in a list (default title Locations)
  notify TITLE              Show a notification; --body B gives it a body,
                            --level L its level (info, warning or error)
  ping                      Check that the editor answers
  - [--title T] [--mode M]  Show standard input in a new buffer
  cd [DIR]                  List DIR (or this directory) in the selected window
  pwd                       Print the directory of the selected window
  yank                      Print the newest kill
  put                       Make standard input the newest kill
  shell-init fish|bash|zsh  Print the shell functions `e` (open files) and
                            `cdn` (cd to `ned pwd`)
  agent COMMAND …           Manage agent sessions. See ned agent --help
  propose PATH              Propose new text from --stdin (default) or
                            --from FILE, or a diff from --patch FILE
                            (--patch - reads stdin). Use --title T to name it
  checkpoint [create]       Save this worktree's state (optional --label L)
  checkpoint list           List checkpoints, newest first
  checkpoint diff [N]       List changes since N or the newest checkpoint
                            (--patch prints a unified diff)
  checkpoint restore [N]    Restore all files, or limit to paths with -- PATH…
  review [N]                Review changes since N or the newest checkpoint.
                            Add --wait to block until the review ends.
                            Use --session S with review or checkpoint commands
  hook claude|codex EVENT   Forward an agent's hook to the editor
  mcp                       Run the MCP server for agents
  skill                     Print the agents' skill file
  api schema                Print the protocol's schema; --breaking OLD lists
                            what breaks clients of the schema in file OLD

Options:
  -c, --create-frame        Open a new window of the running editor, or start it
  --daemon                  Start the editor's server without a window, detached
                            from this terminal
  --wait FILE               Edit FILE and wait until it is done (exit 0) or
                            cancelled (exit 1)
  --askpass PROMPT          Ask PROMPT in the editor and print the answer
  --socket PATH             Give this first to use a running editor's socket.
                            Never starts ned. Excludes hook, mcp, --daemon,
                            --askpass, --register and --unregister
  --eval LUA                Evaluate Lua in the editor (users only)
  --register [--dry-run]    Windows: make this unpacked ned known to Windows
                            for you alone (Open with, the Start menu, `ned` on
                            your Path); --dry-run prints what it would write
  --unregister [--dry-run]  Windows: remove that registration again
  -h, --help                Print this help
  --version                 Print the version

Window options (after -c):
  --class NAME              Give the window a class of its own, for window rules
  --set OPTION=VALUE        Give the window its own value of OPTION; repeatable
  --name NAME               Name the new terminal (requires --terminal)
  --terminal [-- CMD…]      Show a new terminal running your shell, or CMD

Without --socket, other startup options go to ned-editor (see ned-editor -h).";

/// These unsupported commands give a usage error instead of opening a file or starting `ned-editor`.
const NOT_COMMANDS: [&str; 3] = ["compile", "recompile", "terminal"];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Personality {
    Ned,
    Edit,
    Askpass,
}

fn personality(argv0: &OsStr) -> Personality {
    let name = Path::new(argv0)
        .file_stem()
        .and_then(OsStr::to_str)
        .unwrap_or_default();
    let matches = |stem: &str| {
        if ned_platform::RUNNING_ON_WINDOWS {
            name.eq_ignore_ascii_case(stem)
        } else {
            name == stem
        }
    };
    if matches("ned-edit") {
        Personality::Edit
    } else if matches("ned-askpass") {
        Personality::Askpass
    } else {
        Personality::Ned
    }
}

/// A report may be piped to a reader such as `head` that exits early.
/// Check the flush too, so a full disk still makes the command fail.
pub fn write_report(program: &str, text: impl std::fmt::Display) -> i32 {
    match write_output(&mut std::io::stdout().lock(), program, text) {
        Ok(()) => exit::OK,
        Err(code) => code,
    }
}

/// On a closed pipe, stop a stream of reports with a successful exit code.
fn write_output(
    out: &mut impl std::io::Write,
    program: &str,
    text: impl std::fmt::Display,
) -> Result<(), i32> {
    write!(out, "{text}").and_then(|()| out.flush()).map_err(|err| {
        if err.kind() == std::io::ErrorKind::BrokenPipe {
            exit::OK
        } else {
            eprintln!("{program}: standard output: {err}");
            exit::FAILED
        }
    })
}

fn report(text: impl std::fmt::Display) -> i32 {
    write_report("ned", text)
}

pub fn main() -> ExitCode {
    let mut args = std::env::args_os();
    let argv0 = args.next().unwrap_or_default();
    let rest: Vec<OsString> = args.collect();
    let code = match personality(&argv0) {
        Personality::Edit => edit::main(&rest, None),
        Personality::Askpass => askpass::main(&rest),
        Personality::Ned => dispatch(rest),
    };
    ExitCode::from(u8::try_from(code).unwrap_or(1))
}

fn dispatch(mut args: Vec<OsString>) -> i32 {
    if args.first().is_some_and(|arg| arg == "--socket") && args.get(1).is_none_or(|path| path.is_empty()) {
        return usage("--socket needs an endpoint");
    }
    let socket = take_socket(&mut args);
    let Some(first) = args.first().map(|a| a.to_string_lossy().into_owned()) else {
        return probe::open_or_start(args, socket.as_deref());
    };
    let rest = &args[1..];
    if socket.is_some()
        && matches!(
            first.as_str(),
            "--daemon" | "--askpass" | "hook" | "mcp" | "--register" | "--unregister"
        )
    {
        return usage(&format!("{first} does not accept --socket"));
    }
    match first.as_str() {
        "-h" | "--help" | "help" => report(format_args!("{USAGE}\n")),
        "--version" => report(format_args!("{}\n", ned_platform::VERSION_LINE)),
        "--wait" => edit::main(rest, socket.as_deref()),
        "--terminal" => usage("--terminal requires -c"),
        "-c" | "--create-frame" => server::create_frame(rest, socket.as_deref()),
        "--daemon" => server::daemon(rest),
        "--askpass" => askpass::main(rest),
        "--eval" => client::run("eval", rest, socket),
        "call" | "events" | "read" | "buffers" | "selection" | "diagnostics" | "locations" | "notify"
        | "open" | "ping" => client::run(&first, rest, socket),
        "-" | "cd" | "pwd" | "yank" | "put" => shell::run(&first, rest, socket),
        "shell-init" => shell::init(rest),
        "api" => client::api(rest),
        "skill" => report(SKILL),
        "agent" => agent::main(rest, socket),
        "propose" => propose::main(rest, socket),
        "checkpoint" => review::checkpoint_main(rest, socket),
        "review" => review::main(rest, socket),
        "hook" => hook::main(rest),
        "mcp" => mcp::main(rest),
        // On Windows the editor launches this helper with elevated rights for privileged saves.
        flag if flag == ned_platform::fs::privileged::ELEVATED_COPY => {
            ned_platform::fs::privileged::elevated_copy_main(rest)
        }
        flag if ned_platform::RUNNING_ON_WINDOWS && flag == ned_platform::proc::opener::SHELL_OPEN => {
            std::process::exit(ned_platform::proc::opener::shell_open_main(rest))
        }
        "--register" => register::main(register::Action::Register, rest),
        "--unregister" => register::main(register::Action::Unregister, rest),
        verb if NOT_COMMANDS.contains(&verb) => usage(&format!("`{verb}` is not a ned command")),
        _ => probe::open_or_start(args, socket.as_deref()),
    }
}

fn take_socket(args: &mut Vec<OsString>) -> Option<PathBuf> {
    if args.first().is_some_and(|a| a == "--socket") && args.len() >= 2 {
        let path = PathBuf::from(args.remove(1));
        args.remove(0);
        return Some(path);
    }
    None
}

fn usage(message: &str) -> i32 {
    eprintln!("Usage: ned [OPTION…] [FILE…] or ned COMMAND [ARG…] (see ned --help)\nned: {message}");
    exit::USAGE
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn args(list: &[&str]) -> Vec<OsString> {
        list.iter().map(OsString::from).collect()
    }

    #[test]
    fn help_fits_the_terminal_and_aligns_descriptions() {
        let problems = ned_api_proto::usage::misalignments(USAGE);
        assert!(problems.is_empty(), "{}", problems.join("\n"));
    }

    #[test]
    fn command_help_does_not_require_a_running_editor() {
        for command in ["agent", "call"] {
            for option in ["-h", "--help"] {
                assert_eq!(dispatch(args(&["--socket", "unused", command, option])), exit::OK);
            }
        }
    }

    #[test]
    fn help_shows_the_portable_helper_commands() {
        assert!(USAGE.contains("--wait FILE"));
        assert!(USAGE.contains("--askpass PROMPT"));
        assert!(!USAGE.contains("ned-edit FILE"));
        assert!(!USAGE.contains("ned-askpass PROMPT"));
    }

    #[test]
    fn argv0_names_the_personality() {
        assert_eq!(
            personality(OsStr::new("/run/user/1000/ned/bin/ned-edit")),
            Personality::Edit
        );
        assert_eq!(personality(OsStr::new("ned-askpass")), Personality::Askpass);
        assert_eq!(personality(OsStr::new("/usr/bin/ned")), Personality::Ned);
        assert_eq!(personality(OsStr::new("ned-edit.exe")), Personality::Edit);
        for (name, helper) in [
            ("NED-EDIT.EXE", Personality::Edit),
            ("Ned-AskPass.exe", Personality::Askpass),
        ] {
            let expected = if ned_platform::RUNNING_ON_WINDOWS {
                helper
            } else {
                Personality::Ned
            };
            assert_eq!(personality(OsStr::new(name)), expected);
        }
    }
}
