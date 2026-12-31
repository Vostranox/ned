// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! `locations.show` prints zero-based wire positions in the one-based format used by
//! compilation and grep buffers. Target columns stay zero-based.

use ned_core::list::{self, FileRef, Item, ItemKind, LocPos, Target};
use std::fmt::Write as _;
use std::ops::Range;
use std::time::Instant;

use futures_util::future::BoxFuture;
use ned_api_proto::methods::{LocationItem, LocationsParams, LocationsResult, LocationsShow};
use ned_base::{BufferId, CallerId, ErrorKind, WireId};
use ned_core::buffer::{BufferFlags, BufferSpec};
use ned_core::edit::open_tx::{Caps, Origin};
use ned_core::edit_session::show_aside;
use ned_core::mode::{self, activate};
use ned_core::redisplay::modeline::WorkNotice;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::view::display_rule::{DisplayAction, DisplayParams};
use ned_core::{BufferKind, Cx};
use ned_rpc::RpcError;

use super::{Exec, MethodCx, failure, refused, typed};
use crate::server::policy::Policy;

const MODES: [&str; 2] = [list::RESULTS_MODE, "page"];

const KIND: &str = "locations";

fn listing(items: &[LocationItem]) -> (String, Vec<(Range<usize>, Item)>) {
    let mut targets = Vec::with_capacity(items.len());
    let mut text = String::new();
    for item in items {
        let start = text.len();
        let _ = write!(text, "{}:{}", item.path, item.line.saturating_add(1));
        if let Some(col) = item.col {
            let _ = write!(text, ":{}", col.saturating_add(1));
        }
        let _ = writeln!(
            text,
            ": {}",
            item.text.as_deref().unwrap_or("").replace('\n', " ")
        );
        let target = Target::Location {
            file: FileRef::Path(item.path.clone().into()),
            at: LocPos::LineCol {
                line: item.line.saturating_add(1),
                col: item.col.unwrap_or(0),
                unit: ned_base::ColumnUnit::Utf16,
            },
            end: None,
        };
        targets.push((
            start..text.len() - 1,
            Item::new(ItemKind::Match).with_target(target),
        ));
    }
    (text, targets)
}

struct Receiving {
    caller: CallerId,
    started: Instant,
    _notice: WorkNotice,
}

fn fill(
    cx: &mut Cx<'_>,
    caller: CallerId,
    params: &LocationsParams,
    text: &str,
    mut rows: Vec<(Range<usize>, Item)>,
) -> Result<BufferId, RpcError> {
    let name = format!("Locations: {}", params.title);
    let now = cx.services().clock.now();
    let ed = cx.editor();
    let (buffer, created) = if let Some(wire) = params.buffer {
        let id = BufferId::from_wire(wire)
            .filter(|&id| {
                ed.buffers
                    .get(id)
                    .and_then(|b| b.ext.get::<Receiving>())
                    .is_some_and(|s| s.caller == caller)
            })
            .ok_or_else(|| refused(ErrorKind::Conflict, "This locations stream is closed"))?;
        (id, false)
    } else {
        match ed.buffers.find(KIND, &name).filter(|id| {
            ed.buffers
                .get(*id)
                .is_some_and(|b| b.ext.get::<Receiving>().is_none())
        }) {
            Some(buffer) => (buffer, false),
            None => {
                let spec = BufferSpec::new(&name, BufferKind::Special)
                    .tool(KIND)
                    .with_flags(BufferFlags::READ_ONLY);
                (ed.create_buffer(spec), true)
            }
        }
    };
    ed.flush(buffer);
    let len = ed.buffers.get(buffer).map_or(0, |b| b.text().len());
    let start = if params.buffer.is_some() { len } else { 0 };
    {
        let mut tx = cx
            .edit_with(buffer, Origin::Api(caller), Caps::WRITABLE | Caps::NO_UNDO)
            .map_err(|err| failure(&err))?;
        tx.replace(start..len, text).map_err(|err| failure(&err))?;
    }
    if created && let Some(mode) = MODES.iter().find_map(|m| mode::named(cx.editor(), m)) {
        activate::set_major(cx, buffer, mode).map_err(|err| refused(ErrorKind::Internal, err.to_string()))?;
    }
    let notice = (params.more && params.buffer.is_none())
        .then(|| WorkNotice::say(cx, &format!("Reading locations for {}…", params.title)));
    let ed = cx.editor();
    ed.flush(buffer);
    if let Some(b) = ed.buffers.get_mut(buffer) {
        let items = b.derived().items;
        if params.buffer.is_none() {
            items.replace_all(rows);
        } else {
            for (range, _) in &mut rows {
                range.start += start;
                range.end += start;
            }
            items.extend(rows);
        }
        items.set_locus(true);
        let count = items.len();
        if let Some(notice) = notice {
            b.ext.insert(Receiving {
                caller,
                started: now,
                _notice: notice,
            });
        } else {
            let stream = if params.more {
                None
            } else {
                b.ext.remove::<Receiving>()
            };
            if let Some(reason) = &params.error {
                let mut message = format!("{}: {count} locations, {reason}", params.title);
                if let Some(stream) = stream {
                    let elapsed = now.saturating_duration_since(stream.started);
                    let _ = write!(message, " in {:.1}s", elapsed.as_secs_f64());
                }
                ed.message(message);
            }
        }
    }
    if params.buffer.is_none() {
        list::locus::set_last(ed, buffer);
        show_aside(cx, buffer, DisplayAction::BottomPopup, DisplayParams::POPUP);
    }
    Ok(buffer)
}

/// Keeps completed rows available when a producer goes away before its final batch.
pub(crate) fn disconnected(cx: &mut Cx<'_>, caller: CallerId) {
    let now = cx.services().clock.now();
    let ed = cx.editor();
    let buffers: Vec<_> = ed
        .buffers
        .iter()
        .filter_map(|(id, b)| {
            b.ext
                .get::<Receiving>()
                .filter(|r| r.caller == caller)
                .map(|_| id)
        })
        .collect();
    for id in buffers {
        if let Some(b) = ed.buffers.get_mut(id)
            && let Some(stream) = b.ext.remove::<Receiving>()
        {
            let text = format!(
                "{}: input closed after {} locations in {:.1}s",
                b.name(),
                b.items.len(),
                now.saturating_duration_since(stream.started).as_secs_f64()
            );
            ed.message(text);
        }
    }
}

fn show(cx: MethodCx, params: LocationsParams) -> BoxFuture<'static, Result<LocationsResult, RpcError>> {
    Box::pin(async move {
        let caller = cx.caller.id;
        let (text, rows) = listing(&params.items);
        let buffer = cx
            .change("ned-api locations.show", move |cx| {
                fill(cx, caller, &params, &text, rows)
            })
            .await?;
        Ok(LocationsResult {
            buffer: buffer.to_wire(),
        })
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.api_method(typed::<LocationsShow>(Exec::Call, false, Policy::Allow, show));
    Ok(())
}
