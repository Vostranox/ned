// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Report each copy left by an interrupted in-place save once. Never restore it
//! automatically because the file may already contain the complete new text.

use std::borrow::Cow;

use ned_base::{BufferId, CancelToken, Prio};
use ned_platform::fs::save_copies::{self, LeftCopy};

use super::recover::MAX_AGE;
use super::save;
use super::visit::{seen_id, shown};
use crate::cx::{AsyncCx, Cx};
use crate::prompt::notify::{Notification, notify};

#[derive(Default)]
struct Untold(Vec<LeftCopy>);

/// A visit can finish before the startup scan finds its copy.
pub(super) async fn at_startup(core: &AsyncCx) {
    let Ok(Some(copies)) = core.read(|r| save::copies(r.editor())) else {
        return;
    };
    let looking = core.services().cpu.run(Prio::Io, CancelToken::never(), move |_| {
        save_copies::left(&copies, MAX_AGE)
    });
    let left = match looking.await {
        Ok(Ok(left)) => left,
        Ok(Err(err)) => {
            tracing::warn!(target: "ned_core", "cannot look for safety copies: {err}");
            return;
        }
        Err(_) => return,
    };
    if left.is_empty() {
        return;
    }
    let _ = core.update(|cx| {
        let ed = cx.editor();
        ed.ext.get_or_default::<Untold>().0 = left;
        let open: Vec<BufferId> = ed.buffers.iter().map(|(id, _)| id).collect();
        for buffer in open {
            tell(cx, buffer);
        }
    });
}

pub(super) fn tell(cx: &mut Cx<'_>, buffer: BufferId) {
    let ed = cx.editor();
    let Some(untold) = ed.ext.get_mut::<Untold>().filter(|untold| !untold.0.is_empty()) else {
        return;
    };
    let Some(b) = ed.buffers.get(buffer) else {
        return;
    };
    let Some(file) = &b.file else {
        return;
    };
    let real = file.canonical.as_ref().unwrap_or(&file.path).clone();
    let id = seen_id(b);
    let found: Vec<LeftCopy> = untold
        .0
        .extract_if(.., |copy| {
            copy.referent == real || (id.is_some() && copy.id == id)
        })
        .collect();
    let name = b.name().clone();
    for copy in found {
        // For a match by file id, show the name used at save time.
        let name = if copy.referent == real {
            Cow::Borrowed(&*name)
        } else {
            Cow::Owned(shown(&copy.referent).to_string())
        };
        let text = format!(
            "A copy of {name} from before an interrupted save is at {}",
            shown(&copy.path)
        );
        notify(cx, Notification::info(&text));
        let marking = cx
            .services()
            .cpu
            .run(Prio::Io, CancelToken::never(), move |_| save_copies::told(&copy));
        cx.services().rt.spawn(async move {
            if let Ok(Err(err)) = marking.await {
                tracing::warn!(target: "ned_core", "a safety copy will be named again: {err}");
            }
        });
    }
}
