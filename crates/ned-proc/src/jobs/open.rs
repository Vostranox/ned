// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Detached programs can outlive ned. Unix openers and remote launches report success when the
//! launcher backgrounds the command. Direct launches wait for the program to start.

use std::ffi::{OsStr, OsString};
use std::io;
use std::path::PathBuf;

use ned_base::CancelToken;
use ned_platform::proc::{Session, SpawnCommand, opener};

use super::supervise::spawn_error;
use super::{Backend, JobError, Jobs};
use crate::{Capture, ChildContext, ExitStatus, JobIo, JobSpec, KillPolicy, Owner};

const DETACHED: &str = r#"command -v "$1" >/dev/null 2>&1 || exit 127; "$@" </dev/null >/dev/null 2>&1 &"#;

/// Check the remote program and its shebang interpreter before backgrounding or startup failures
/// will be silent. Read the first line even if it lacks a final newline.
/// Keep exit codes in sync with `run_detached` (125 read, 126 interpreter, 127 program).
const LAUNCHED: &str = r#"p=$(command -v "$1") || exit 127
runs() {
  [ -x "$1" ] || return 1
  case $1 in */env) ;; *) return 0 ;; esac
  shift
  while [ $# -gt 0 ]; do
    case $1 in -*|*=*) shift ;; *) command -v "$1" >/dev/null 2>&1; return ;; esac
  done
}
if [ -f "$p" ]; then
  [ -r "$p" ] || exit 125
  line=
  IFS= read -r line < "$p" 2>/dev/null || :
  case $line in
    '#!'*) set -f; runs ${line#??} || { set +f; exit 126; }; set +f ;;
  esac
fi
"$@" </dev/null >/dev/null 2>&1 &"#;

impl Jobs {
    /// `owner` identifies the Unix launcher job. Windows starts the opener directly.
    pub async fn open_detached(
        &self,
        program: &OsStr,
        first: &[OsString],
        target: &OsStr,
        cwd: PathBuf,
        owner: Owner,
    ) -> Result<(), JobError> {
        let Backend::Real(service) = &self.0 else {
            return Err(JobError::Unsupported);
        };
        let program = service.env.program(program);
        if ned_platform::RUNNING_ON_WINDOWS {
            let cmd = SpawnCommand {
                program: program.clone(),
                args: first.to_vec(),
                cwd,
                env: service.env.build(ChildContext::External, &[]),
                session: Session::New,
                raw_args: false,
            };
            return opener::open_windows(&service.rt, cmd, target)
                .await
                .map_err(|err| spawn_error(&program, &err));
        }

        let mut args = Vec::new();
        if opener::uses_launch_services(&program) {
            args.extend(opener::macos_env_args(
                service.env.base(),
                &service.env.build(ChildContext::External, &[]),
            ));
        }
        args.extend_from_slice(first);
        args.push(target.to_owned());
        let label = format!("{} {}", program.to_string_lossy(), target.to_string_lossy());
        self.run_detached(DETACHED, program, args, cwd, ChildContext::External, owner, label)
            .await
    }

    /// Only the remote launcher appears in the job list, under `owner`.
    pub async fn launch_detached(
        &self,
        program: &OsStr,
        args: &[OsString],
        cwd: PathBuf,
        context: ChildContext,
        owner: Owner,
    ) -> Result<(), JobError> {
        let Backend::Real(service) = &self.0 else {
            return Err(JobError::Unsupported);
        };
        let program = service.env.program(program);
        if ned_platform::fs::ssh::is_remote(&cwd) {
            let label = std::iter::once(program.as_os_str())
                .chain(args.iter().map(OsString::as_os_str))
                .map(OsStr::to_string_lossy)
                .collect::<Vec<_>>()
                .join(" ");
            return self
                .run_detached(LAUNCHED, program, args.to_vec(), cwd, context, owner, label)
                .await;
        }
        let cmd = SpawnCommand {
            program: program.clone(),
            args: args.to_vec(),
            cwd,
            env: service.env.build(context, &[]),
            session: Session::New,
            raw_args: false,
        };
        opener::start_detached(&service.rt, cmd)
            .await
            .map_err(|err| spawn_error(&program, &err))
    }

    #[expect(clippy::too_many_arguments, reason = "each launcher passes its job's parts")]
    async fn run_detached(
        &self,
        script: &str,
        program: OsString,
        rest: Vec<OsString>,
        cwd: PathBuf,
        context: ChildContext,
        owner: Owner,
        label: String,
    ) -> Result<(), JobError> {
        let mut args = vec!["-c".into(), script.into(), "sh".into(), program.clone()];
        args.extend(rest);
        let finished = self
            .run(JobSpec {
                program: "sh".into(),
                args,
                cwd,
                context,
                extra_env: Vec::new(),
                io: JobIo::Pipes {
                    stdin: false,
                    stdout: Capture::Discard,
                    stderr: Capture::Discard,
                },
                input: None,
                label,
                session: Session::New,
                owner,
                kill: KillPolicy::immediate(),
                cancel: CancelToken::detached(),
                query_on_exit: false,
            })
            .await?;
        match finished.exit.status {
            ExitStatus::Code(0) => Ok(()),
            ExitStatus::Code(127) => Err(spawn_error(
                &program,
                &io::Error::new(io::ErrorKind::NotFound, "it is not installed"),
            )),
            ExitStatus::Code(126) => Err(spawn_error(
                &program,
                &io::Error::new(
                    io::ErrorKind::NotFound,
                    "the interpreter its script names is not installed",
                ),
            )),
            ExitStatus::Code(125) => Err(spawn_error(
                &program,
                &io::Error::new(io::ErrorKind::PermissionDenied, "its file cannot be read"),
            )),
            _ => Err(spawn_error(&program, &io::Error::other("its launcher failed"))),
        }
    }
}
