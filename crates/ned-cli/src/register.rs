// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Register the Windows zip for the current user without admin rights.

use std::ffi::OsString;
use std::path::Path;

use ned_api_proto::errors::exit;
use ned_platform::path::shown;
use ned_platform::register::{self, Scope};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Register,
    Unregister,
}

pub fn main(action: Action, rest: &[OsString]) -> i32 {
    let dry_run = match rest {
        [] => false,
        [flag] if flag == "--dry-run" => true,
        _ => {
            return super::usage(
                "--register and --unregister take only --dry-run (they register this copy of ned for \
                 you alone; nothing is ever registered machine-wide)",
            );
        }
    };
    let cli = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(err) => {
            eprintln!("ned: cannot tell where ned.exe is: {err}");
            return exit::FAILED;
        }
    };
    run(action, &cli, dry_run, &Scope::User)
}

fn run(action: Action, cli: &Path, dry_run: bool, scope: &Scope) -> i32 {
    let done = match (action, dry_run) {
        (_, true) => preview(action, cli, scope),
        (Action::Register, false) => {
            register::register(cli, scope).map(|link| confirmation(cli, Some(&link)))
        }
        (Action::Unregister, false) => register::unregister(cli, scope).map(|()| confirmation(cli, None)),
    };
    match done {
        Ok(message) => {
            println!("{message}");
            exit::OK
        }
        Err(err) => {
            eprintln!("ned --{}: {err}", name(action));
            exit::FAILED
        }
    }
}

fn preview(action: Action, cli: &Path, scope: &Scope) -> std::io::Result<String> {
    let (verb, lines) = match action {
        Action::Register => (
            "write",
            register::plan(cli).describe(register::start_menu(scope).as_deref()),
        ),
        Action::Unregister => ("remove", register::preview_unregister(cli, scope)?),
    };
    Ok(format!(
        "ned --{} would {verb}, for this user only:\n  {}",
        name(action),
        lines.join("\n  ")
    ))
}

fn confirmation(cli: &Path, shortcut: Option<&Path>) -> String {
    let Some(shortcut) = shortcut else {
        return "ned: removed the recorded Windows registration".to_owned();
    };
    format!(
        "ned: registered {} for you (Open with, \"Open with {product}\", `ned` on your Path, the Start \
         menu entry {}); `ned --unregister` removes it",
        shown(&register::plan(cli).gui),
        shown(shortcut),
        product = ned_platform::PRODUCT_NAME,
    )
}

fn name(action: Action) -> &'static str {
    match action {
        Action::Register => "register",
        Action::Unregister => "unregister",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dry_run_changes_nothing_anywhere() {
        let cli = Path::new(r"C:\ned\ned.exe");
        assert_eq!(run(Action::Register, cli, true, &Scope::User), exit::OK);
        ned_platform::dirs::arm_test_guard();
        let expected = if ned_platform::RUNNING_ON_WINDOWS {
            exit::FAILED
        } else {
            exit::OK
        };
        assert_eq!(run(Action::Unregister, cli, true, &Scope::User), expected);
    }

    #[test]
    fn tests_never_register_for_the_user() {
        // Arm the guard before a real registration so the user's registry stays untouched.
        ned_platform::dirs::arm_test_guard();
        assert_eq!(
            run(
                Action::Register,
                Path::new(r"C:\ned\ned.exe"),
                false,
                &Scope::User
            ),
            exit::FAILED
        );
    }
}
