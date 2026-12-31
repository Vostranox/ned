// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::time::Duration;

use futures_util::future::{self, Either, LocalBoxFuture};
use ned_core::command::{Args, CmdError, CmdResult, CommandDef, Handler, Invocation};
use ned_core::cx::AsyncCx;
use ned_core::option::opt;
use ned_core::prompt::keys::{ascii_of, char_of};
use ned_core::prompt::{self, Asker};
use ned_core::registry::{RegisterError, Registrar};
use ned_search::buffer::Searcher;
use ned_search::regex::{CaseMode, Pattern};

ned_core::declare_options! {
    /// How long `jump.char_timer` waits for another character before it labels the places of those typed, in
    /// milliseconds.
    pub TIMEOUT_MS: u64 = "jump.char_timeout_ms", default 500, scopes GLOBAL, flags PERSIST, example 300;
}

/// Soft byte limit. Keep the character that crosses it whole.
const MAX_TYPED: usize = 64;

fn push_typed(typed: &mut String, c: char) {
    if typed.len() < MAX_TYPED {
        typed.push(c);
    }
}

enum Next {
    Char(char),
    Back,
    Done,
    Quit,
}

/// Reads the next key within `timeout` when the input is nonempty.
async fn next(
    core: &AsyncCx,
    inv: &Invocation,
    label: &str,
    timeout: Option<Duration>,
) -> Result<Next, CmdError> {
    let reading = std::pin::pin!(prompt::read_key(core, Asker::of(inv), label));
    let key = match timeout {
        None => reading.await?,
        Some(timeout) => {
            let deadline = core.services().clock.now() + timeout;
            let waiting = std::pin::pin!(core.sleep_until(deadline));
            match future::select(reading, waiting).await {
                Either::Left((key, _)) => key?,
                Either::Right(((), _)) => return Ok(Next::Done),
            }
        }
    };
    Ok(match char_of(ascii_of(key)) {
        Some('\r') => Next::Done,
        Some('\u{7f}') => Next::Back,
        Some('\u{1b}') => Next::Quit,
        Some(c) if !c.is_control() => Next::Char(c),
        _ => Next::Quit,
    })
}

fn searcher_of(typed: &str) -> Result<Searcher, CmdError> {
    Searcher::new(&Pattern::literal(typed, CaseMode::Fold)).map_err(|e| CmdError::user(e.to_string()))
}

fn char_timer(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let timeout =
            core.read(|r| Duration::from_millis(opt(r.editor(), TIMEOUT_MS, inv.buffer, inv.view)))?;
        let mut typed = String::new();
        loop {
            let label = if typed.is_empty() {
                "char: ".to_owned()
            } else {
                format!("char: {typed}")
            };
            let wait = (!typed.is_empty()).then_some(timeout);
            match next(&core, &inv, &label, wait).await? {
                Next::Char(c) => push_typed(&mut typed, c),
                Next::Back => {
                    typed.pop();
                }
                Next::Done if typed.is_empty() => {}
                Next::Done => break,
                Next::Quit => return Ok(()),
            }
        }
        let searcher = searcher_of(&typed)?;
        crate::labels::jump_to_matches(&core, &inv, &searcher, None).await
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    reg.command(CommandDef::anywhere(
        "jump.char_timer",
        "Read characters until none comes for `jump.char_timeout_ms`, then jump to one of their visible \
         places, labelled as `jump.line` labels lines. Input stops growing at about 64 bytes: the character \
         that reaches the limit is kept whole.",
        Handler::Async(char_timer),
    ))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finding_484_the_character_that_crosses_the_limit_stays_whole() {
        let mut typed = "a".repeat(MAX_TYPED - 1);
        push_typed(&mut typed, '😀');
        assert_eq!(typed.len(), MAX_TYPED + 3, "the whole four-byte character");
        assert!(typed.ends_with('😀'));
        push_typed(&mut typed, 'b');
        assert_eq!(typed.len(), MAX_TYPED + 3, "nothing more once past the limit");
    }
}
