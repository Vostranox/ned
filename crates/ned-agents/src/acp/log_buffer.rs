// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The engine removes message bodies before storage so the log remains safe to show after disconnect.

use std::fmt::Write as _;
use std::sync::Arc;

use ned_acp::log::{Direction, LogEntry};
use ned_base::BufferId;
use ned_core::buffer::{BufferFlags, BufferKind, BufferSpec};
use ned_core::command::def::CmdResult;
use ned_core::command::invocation::Invocation;
use ned_core::edit::open_tx::{Caps, Origin};
use ned_core::view::{DisplayAction, DisplayParams, display_buffer};
use ned_core::{AsyncCx, CmdError};
use ned_text::HistoryPolicy;

use super::{buffer, session};
use crate::hub;

const LOG_KIND: &str = "acp-log";

pub(crate) fn line(entry: &LogEntry) -> String {
    let mark = match entry.direction {
        Direction::Out => "→",
        Direction::In => "←",
        Direction::Stderr => "!",
        Direction::Event => "·",
    };
    let mut line = format!(
        "{:>8.3} {mark}  {}",
        entry.at.as_secs_f64(),
        buffer::shown(&entry.text)
    );
    if entry.cut > 0 {
        let _ = write!(line, " … ({} more bytes)", entry.cut);
    }
    line.push('\n');
    line
}

/// `agents.acp_log`: shows the current ACP session's traffic log.
pub(crate) async fn command(core: AsyncCx, inv: Invocation) -> CmdResult {
    let id = hub::target(&core, &inv).await?;
    core.update(|cx| {
        let ed = cx.editor();
        let name = hub::name_of(ed, id).ok_or_else(hub::gone)?;
        let link =
            hub::acp_ref(ed, id).ok_or_else(|| CmdError::user(format!("{name} does not run through ACP")))?;
        let (conn, log) = (link.conn, Arc::clone(link.handle.log()));
        // Retry replaces the session but keeps the thread buffer.
        let thread = session::buffer_of(ed, id).ok_or_else(hub::gone)?;
        let shown = ed.buffers.get(thread).and_then(|b| b.ext.get::<Shown>()).copied();
        let last = shown.filter(|shown| {
            ed.flush(shown.buffer);
            ed.buffers.get(shown.buffer).is_some_and(|b| {
                b.kind == BufferKind::Special
                    && b.file.is_none()
                    && b.props.kind.as_ref() == LOG_KIND
                    && b.flags.contains(BufferFlags::READ_ONLY)
                    && b.text().stamp() == shown.stamp
            })
        });
        let b = match last {
            Some(shown) => shown.buffer,
            None => ed.create_buffer(BufferSpec {
                history: HistoryPolicy::None,
                flags: BufferFlags::READ_ONLY,
                ..BufferSpec::new(&format!("{name} ACP log"), BufferKind::Special).tool(LOG_KIND)
            }),
        };
        let len = ed.buffers.get(b).ok_or_else(hub::gone)?.text().len();
        let last = last.filter(|shown| shown.conn == conn);
        let seq = last.map_or(0, |shown| shown.seq);
        let entries = log.after(seq);
        let mut text = String::new();
        if let Some(first) = entries.first() {
            let missed = first.seq - seq - 1;
            if missed > 0 {
                let noun = if missed == 1 { "entry" } else { "entries" };
                let _ = writeln!(text, "… {missed} log {noun} omitted");
            }
        }
        text.extend(entries.iter().map(line));
        if last.is_none() || !entries.is_empty() {
            let start = if last.is_some() { len } else { 0 };
            cx.edit_with(b, Origin::Provider, Caps::WRITABLE | Caps::NO_UNDO)
                .and_then(|mut tx| tx.replace(start..len, &text))
                .map_err(|err| CmdError::user(err.to_string()))?;
            let seq = entries.last().map_or(seq, |entry| entry.seq);
            let ed = cx.editor();
            ed.flush(b);
            let stamp = ed.buffers.get(b).ok_or_else(hub::gone)?.text().stamp();
            ed.buffers
                .get_mut(thread)
                .ok_or_else(hub::gone)?
                .ext
                .insert(Shown {
                    buffer: b,
                    conn,
                    seq,
                    stamp,
                });
        }
        display_buffer(cx, b, DisplayAction::Same, DisplayParams::PLAIN)
            .ok_or_else(|| CmdError::user("No window to show the log in"))?;
        Ok(())
    })?
}

#[derive(Clone, Copy)]
struct Shown {
    buffer: BufferId,
    conn: u64,
    seq: u64,
    stamp: u64,
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn a_line_shows_the_time_the_direction_and_control_characters_as_text() {
        let entry = LogEntry {
            seq: 1,
            at: Duration::from_millis(1250),
            direction: Direction::Stderr,
            text: "bad\u{1b}[31m".into(),
            cut: 0,
        };
        assert_eq!(line(&entry), "   1.250 !  bad\\u{1b}[31m\n");
        let cut = LogEntry {
            direction: Direction::Out,
            cut: 10,
            text: "{}".into(),
            ..entry
        };
        assert_eq!(line(&cut), "   1.250 →  {} … (10 more bytes)\n");
    }
}
