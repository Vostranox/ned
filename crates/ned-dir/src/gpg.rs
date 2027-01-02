// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2027 Vostranox

//! A decrypted view has no file binding. Only publish stdout after GnuPG confirms
//! decryption and exits successfully. In particular, a failed check can follow output.

use std::path::Path;

use ned_base::{BufferId, CancelToken, ErrorKind, Prio};
use ned_core::buffer::{BufferFlags, BufferKind, BufferSpec, Visibility, name};
use ned_core::event::EventKind;
use ned_core::files::{Quotes, encoding};
use ned_core::redisplay::modeline::RunningActivity;
use ned_core::{AsyncCx, CmdError};
use ned_proc::{Capture, ChildContext, ExitStatus, JobError, JobIo, JobSpec, KillPolicy, Owner, Session};
use ned_text::HistoryPolicy;

const LIMIT: usize = 64 << 20;

pub(crate) async fn open(core: &AsyncCx, path: &Path) -> Result<BufferId, CmdError> {
    let dir = path
        .parent()
        .ok_or_else(|| CmdError::user("No parent directory"))?;
    let services = core.services();
    let cancel = core
        .invocation()
        .map_or_else(CancelToken::detached, |inv| inv.cancel.clone());
    let _activity = RunningActivity::begin_for(core, "gpg", "Decrypting with GnuPG".into(), Some(&cancel))?;
    let spec = JobSpec {
        program: services.env.program("gpg".as_ref()),
        args: vec![
            "--batch".into(),
            "--no-tty".into(),
            "--no-auto-key-retrieve".into(),
            "--status-fd=2".into(),
            "--max-output".into(),
            (LIMIT + 1).to_string().into(),
            "--output".into(),
            "-".into(),
            "--decrypt".into(),
            "--".into(),
            path.into(),
        ],
        cwd: ned_platform::dirs::home().unwrap_or_else(|| dir.to_owned()),
        context: ChildContext::Job,
        extra_env: vec![],
        io: JobIo::Pipes {
            stdin: false,
            stdout: Capture::Collect { limit: LIMIT },
            stderr: Capture::Collect { limit: 64 << 10 },
        },
        input: None,
        label: "gpg --decrypt".into(),
        session: Session::New,
        owner: Owner::Feature("gpg"),
        kill: KillPolicy::immediate(),
        cancel: cancel.clone(),
        query_on_exit: false,
    };
    let result = services.jobs.run(spec).await.map_err(|err| match err {
        JobError::Cancelled => CmdError::Cancelled,
        JobError::Spawn {
            kind: ErrorKind::NotFound,
            ..
        } => CmdError::user("Install GnuPG (gpg) to open encrypted files"),
        _ => CmdError::user(format!("Could not run GnuPG: {err}")),
    })?;
    cancel.check()?;
    if result.truncated {
        return Err(CmdError::user(
            "GnuPG output exceeded the limit (64 MiB of text or 64 KiB of diagnostics)",
        ));
    }
    // Do not echo arbitrary diagnostics, which can include data from the input.
    let status = |code: &[u8]| {
        result.stderr.split(|&b| b == b'\n').any(|line| {
            line.strip_prefix(b"[GNUPG:] ")
                .and_then(|s| s.split(u8::is_ascii_whitespace).next())
                == Some(code)
        })
    };
    if result.exit.status != ExitStatus::Code(0) || !status(b"DECRYPTION_OKAY") {
        let reason = if status(b"NO_SECKEY") {
            "no matching secret key"
        } else if status(b"NODATA") {
            "no OpenPGP message found"
        } else {
            "check your key, passphrase prompt and file"
        };
        return Err(CmdError::user(format!(
            "GnuPG could not decrypt the file ({reason})"
        )));
    }
    let text = services
        .cpu
        .run(Prio::Interactive, cancel.clone(), move |_| {
            encoding::decode(&result.stdout).map(|(text, _)| text)
        })
        .await?
        .map_err(|why| CmdError::user(format!("Cannot display decrypted text: {why}")))?;
    cancel.check()?;
    core.update(|cx| {
        let title = format!("{} (decrypted)", name::file_name(path));
        let mut spec = BufferSpec::new(&title, BufferKind::Special)
            .tool("gpg")
            .in_dir(dir.to_owned())
            .with_flags(BufferFlags::READ_ONLY | BufferFlags::SECRET | BufferFlags::DECRYPTED)
            .with_text(text);
        spec.history = HistoryPolicy::None;
        spec.props.visibility = Some(Visibility::Listed);
        let ed = cx.editor();
        let id = ed.create_buffer(spec);
        if let Some(b) = ed.buffers.get_mut(id) {
            b.ext.insert(Quotes(vec![path.to_owned()]));
        }
        cx.emit(EventKind::BufferCreated, Some(id), Vec::new());
        id
    })
    .map_err(Into::into)
}
