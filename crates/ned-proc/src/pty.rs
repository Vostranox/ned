// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! On Unix a PTY job always leads its own session, regardless of the job spec.
//! On Windows a terminal's shell must exit before its console closes.

use std::ffi::OsStr;

use ned_platform::env::shell::{ShellKind, program_name};
use ned_platform::proc::{Session, SpawnCommand, SpawnIo};
use ned_platform::pty::PtySize;

use crate::env::{EnvPolicy, Reach};
use crate::spec::{ChildContext, JobSpec, PtyProfile};

/// PTY output has no `Capture` limit, so [`Jobs::run`](crate::Jobs::run) uses this one.
pub const RUN_LIMIT: usize = 16 << 20;

pub(crate) fn command(
    env: &EnvPolicy,
    spec: &JobSpec,
    size: PtySize,
    profile: PtyProfile,
) -> (SpawnCommand, SpawnIo) {
    let command = SpawnCommand {
        program: spec.program.clone(),
        args: spec.args.clone(),
        cwd: spec.cwd.clone(),
        env: env.build_for_pty(spec.context, profile, &spec.extra_env),
        session: Session::New,
        raw_args: ShellKind::of(&spec.program).raw_args(),
    };
    let io = if spec.context == ChildContext::Term && is_shell(&spec.program) {
        SpawnIo::Shell(size)
    } else if Reach::TERMINALS.contains(spec.context) || spec.context == ChildContext::Login {
        SpawnIo::Terminal(size)
    } else {
        SpawnIo::Pty(size)
    };
    (command, io)
}

fn is_shell(program: &OsStr) -> bool {
    let name = program_name(&program.to_string_lossy()).to_ascii_lowercase();
    ShellKind::of(program).is_windows() || ned_platform::remote::process::is_shell(OsStr::new(&name))
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use ned_base::CancelToken;

    use super::*;
    use crate::kill::KillPolicy;
    use crate::spec::{JobIo, Owner};

    fn spawn_io(context: ChildContext) -> SpawnIo {
        let size = PtySize::of_cells(80, 24, 8, 16);
        let spec = JobSpec {
            program: OsString::from("login"),
            args: Vec::new(),
            cwd: "/".into(),
            context,
            extra_env: Vec::new(),
            io: JobIo::Pty {
                size,
                profile: PtyProfile::Xterm256,
            },
            input: None,
            label: "login".into(),
            session: Session::New,
            owner: Owner::Editor,
            kill: KillPolicy::terminal(),
            cancel: CancelToken::detached(),
            query_on_exit: false,
        };
        command(&EnvPolicy::from_process(), &spec, size, PtyProfile::Xterm256).1
    }

    #[test]
    fn a_login_runs_in_a_real_terminal_as_terminals_do() {
        let size = PtySize::of_cells(80, 24, 8, 16);
        assert_eq!(spawn_io(ChildContext::Login), SpawnIo::Terminal(size));
        assert_eq!(spawn_io(ChildContext::Term), SpawnIo::Terminal(size));
        assert_eq!(spawn_io(ChildContext::Job), SpawnIo::Pty(size));
    }
}
