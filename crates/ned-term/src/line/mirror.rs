// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Coalesce previews while the shell is busy. The final handover supersedes them.

use std::cell::RefCell;
use std::rc::Rc;

use ned_base::CancelToken;
use ned_core::AsyncCx;
use ned_core::Cx;
use ned_core::runtime::TaskScope;

use crate::shell_integration;

/// A line as the shell shows it: the text before the cursor and after it.
pub(crate) type Parts = (String, String);

#[derive(Debug, Default)]
pub(crate) struct Mirror {
    origin: shell_integration::Prompt,
    /// The initial line or the draft in flight. Unknown after a failed write.
    shown: Option<Parts>,
    /// Only the newest draft waits while a write is in flight.
    wanted: Option<Parts>,
    /// A set key can still be waiting in the shell, even after an undo.
    pub(super) needs_restore: bool,
    writer: Option<CancelToken>,
    closed: bool,
}

impl Mirror {
    pub(crate) fn new(shown: Parts, origin: shell_integration::Prompt) -> Rc<RefCell<Mirror>> {
        Rc::new(RefCell::new(Mirror {
            origin,
            shown: Some(shown),
            ..Mirror::default()
        }))
    }

    fn want(&mut self, parts: Parts) -> Option<CancelToken> {
        if self.closed || self.wanted.as_ref().or(self.shown.as_ref()) == Some(&parts) {
            return None;
        }
        self.wanted = Some(parts);
        if self.writer.is_some() {
            return None;
        }
        let cancel = CancelToken::detached();
        self.writer = Some(cancel.clone());
        Some(cancel)
    }

    fn failed(&mut self) {
        self.shown = None;
    }

    /// Mark the draft as shown before writing so an undo during the write queues the previous line.
    fn next(&mut self) -> Option<Parts> {
        let parts = self.wanted.take()?;
        self.needs_restore = true;
        self.shown = Some(parts.clone());
        Some(parts)
    }
}

pub(crate) fn show(
    cx: &mut Cx<'_>,
    shared: std::sync::Arc<crate::record::TerminalShared>,
    mirror: &Rc<RefCell<Mirror>>,
    parts: Parts,
) {
    let Some(cancel) = mirror.borrow_mut().want(parts) else {
        return;
    };
    let core = cx.core();
    core.spawn_cooperative(
        TaskScope::Detached,
        "terminal.line_mirror",
        cancel.clone(),
        hand_over(core.clone(), shared, Rc::clone(mirror), cancel),
    );
}

async fn hand_over(
    core: AsyncCx,
    shared: std::sync::Arc<crate::record::TerminalShared>,
    mirror: Rc<RefCell<Mirror>>,
    cancel: CancelToken,
) {
    let origin = mirror.borrow().origin;
    while origin.check(&shared).is_ok() {
        let next = mirror.borrow_mut().next();
        let Some(parts) = next else {
            break;
        };
        let Ok(Some(b)) = core.read(|r| crate::manager::buffer_of(r.editor(), &shared)) else {
            break;
        };
        if let Err(err) = shell_integration::set_line(&core, b, &parts.0, &parts.1, &cancel).await {
            mirror.borrow_mut().failed();
            if !matches!(err, ned_core::CmdError::Cancelled) {
                tracing::debug!(%err, "the edited line was not shown in the shell");
            }
            break;
        }
    }
    let mut m = mirror.borrow_mut();
    m.writer = None;
    m.wanted = None;
}

/// A queued key precedes the handover in the PTY. An unsent key can no longer
/// pass the cancellation check, even if its private file finishes later.
pub(crate) fn stop(mirror: &Rc<RefCell<Mirror>>) {
    let mut m = mirror.borrow_mut();
    m.closed = true;
    m.wanted = None;
    if let Some(writer) = &m.writer {
        writer.cancel();
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    pub(crate) fn parts(before: &str, after: &str) -> Parts {
        (before.to_owned(), after.to_owned())
    }

    #[test]
    fn closing_cancels_the_writer_and_discards_only_the_previews() {
        let mirror = Mirror::new(parts("a", ""), Default::default());
        let writer = mirror.borrow_mut().want(parts("ab", "")).unwrap();
        assert!(mirror.borrow_mut().next().is_some());
        assert!(mirror.borrow_mut().want(parts("abc", "")).is_none());
        stop(&mirror);
        assert!(writer.is_cancelled());
        assert!(mirror.borrow_mut().next().is_none());
        assert!(mirror.borrow().needs_restore);
    }

    #[test]
    fn abort_restores_the_original_after_an_undo_failed_to_reach_the_shell() {
        let original = parts("echo", "");
        let mirror = Mirror::new(original.clone(), Default::default());
        let mut m = mirror.borrow_mut();
        assert!(m.want(parts("echo a", "")).is_some());
        assert!(m.next().is_some());
        assert!(m.want(original.clone()).is_none());
        assert_eq!(m.next(), Some(original));
        m.failed();
        assert!(m.shown.is_none());
        assert!(m.needs_restore);
    }
}
