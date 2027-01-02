// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Line input shared by compilation buffers and async shell commands.

use std::sync::{Arc, LazyLock};

use ned_platform::pty::InputFailure;
use ned_proc::JobHandle;
use regex::Regex;

use crate::command::args::{ArgSpec, ArgValue, Initial};
use crate::command::invocation::Invocation;
use crate::prompt::{self, Asker, history};
use crate::runtime::TaskScope;
use crate::{AsyncCx, CmdError, CmdResult, Editor};

/// A prompt can include a URL or key path between the keyword and the final colon.
static PASSWORD: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(?:password|passwd|passphrase|pass phrase|passcode|pin|otp|secret|token|api[ _-]?key|(?:verification|one-time) code)\b[^\n]*[:：]\s*\z",
    )
    .ok()
});

pub fn asks_password(last_line: &str) -> bool {
    PASSWORD.as_ref().is_some_and(|re| re.is_match(last_line))
}

/// A program may start reading a password while the user is already typing.
pub async fn read_line(
    core: &AsyncCx,
    inv: &Invocation,
    history_name: &str,
    secret: bool,
    hidden: impl Fn(&mut Editor) -> bool + 'static,
) -> Result<(Arc<str>, bool), CmdError> {
    let spec = ArgSpec::Text {
        prompt: Arc::from(if secret { "Password: " } else { "Send input: " }),
        history: Some(Arc::from(if secret { history::NONE } else { history_name })),
        initial: if secret { Initial::Masked } else { Initial::Empty },
    };
    let (answer, masked) = prompt::ask_process_input(core, Asker::of(inv), &spec, hidden).await?;
    let ArgValue::Text(line) = answer else {
        return Err(CmdError::user("Input is a line of text"));
    };
    Ok((line, masked))
}

fn too_long(limit: usize) -> String {
    format!("The program reads at most {limit} bytes in one line. Nothing was sent.")
}

/// Keep early input in the job's queue. The PTY actor checks the line limit again
/// after startup and reports any failure to deliver the complete answer.
pub fn write_line(core: &AsyncCx, job: &JobHandle, line: &str, secret: bool) -> CmdResult {
    let oversized = job.is_pty()
        && ned_platform::pty::CANONICAL_LINE_LIMIT
            .is_some_and(|limit| line.len() > limit && line.split('\n').any(|part| part.len() > limit));
    if oversized && let Some(limit) = job.line_limit() {
        return Err(CmdError::user(too_long(limit)));
    }
    let mut bytes = Vec::with_capacity(line.len() + 1);
    bytes.extend_from_slice(line.as_bytes());
    // ConPTY takes Enter as a carriage return. Compilation on Windows uses a pipe.
    bytes.push(if ned_platform::RUNNING_ON_WINDOWS && job.is_pty() {
        b'\r'
    } else {
        b'\n'
    });
    let bytes = bytes.into();
    let receipt = if oversized {
        job.write_if_raw(bytes, secret)
    } else if secret {
        job.write_secret(bytes)
    } else {
        job.write_confirmed(bytes)
    }
    .map_err(|err| CmdError::user(format!("Cannot send input: {err}")))?;
    let notify = core.clone();
    core.spawn(TaskScope::Detached, "shell.input", async move {
        let message = match receipt.await {
            Ok(()) => return,
            Err(InputFailure::LineTooLong(limit)) => too_long(limit),
            Err(err @ InputFailure::Echo) => {
                format!("Cannot send input: {err}. Stop the program and run it again.")
            }
            Err(err) => format!("Cannot send input: {err}."),
        };
        let _ = notify.update(|cx| cx.editor().message_literal(message));
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn password_prompts_are_recognised() {
        assert!(asks_password("[sudo] password for me: "));
        assert!(asks_password("Password:"));
        assert!(asks_password(
            "Enter passphrase for key '/home/me/.ssh/id_ed25519': "
        ));
        assert!(asks_password("Enter PIN: "));
        assert!(asks_password("Verification code: "));
        assert!(asks_password("Paste your access token: "));
        assert!(asks_password("API key: "));
        assert!(asks_password("Password for 'https://me@example.org': "));
        assert!(!asks_password("Name? "));
        assert!(!asks_password("Host key: "));
        assert!(!asks_password("password stored in keyring\n"));
        assert!(!asks_password("spinning: "));
    }
}
