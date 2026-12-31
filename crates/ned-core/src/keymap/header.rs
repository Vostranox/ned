// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Live shortcut labels in generated headers. List edits rely on stable text around
//! the fields, so defer label changes until editing ends.

use ned_base::BufferId;
use smallvec::SmallVec;

use super::describe::{BindingContext, KeyNames};
use crate::buffer::BufferFlags;
use crate::edit::{Caps, Origin};
use crate::list::editable;
use crate::runtime::TaskScope;
use crate::{Cx, Editor};

struct Header {
    line: u32,
    template: &'static str,
    shown: String,
    context: Option<BindingContext>,
    pending: std::rc::Weak<()>,
}

/// Pass `None` when the document no longer has that line.
pub fn watch(ed: &mut Editor, buffer: BufferId, line: u32, template: &'static str, shown: Option<String>) {
    let Some(b) = ed.buffers.get_mut(buffer) else {
        return;
    };
    if let Some(shown) = shown {
        b.ext.insert(Header {
            line,
            template,
            shown,
            context: None,
            pending: Default::default(),
        });
    } else {
        b.ext.remove::<Header>();
    }
}

pub(super) fn refresh(cx: &mut Cx<'_>) {
    let ed = cx.editor();
    let visible: SmallVec<[_; 2]> = ed
        .views
        .iter()
        .filter_map(|(view, v)| {
            let b = ed.buffers.get(v.buffer)?;
            (b.ext.get::<Header>().is_some()
                && b.flags.contains(BufferFlags::READ_ONLY)
                && !editable::is_editing(ed, v.buffer)
                && ed.view_showing(v.buffer) == Some(view))
            .then_some((v.buffer, view))
        })
        .collect();
    for (buffer, view) in visible {
        let ed = cx.editor();
        let context = BindingContext::capture(ed, view);
        let Some(header) = ed.buffers.get_mut(buffer).and_then(|b| b.ext.get_mut::<Header>()) else {
            continue;
        };
        if context == header.context || header.pending.upgrade().is_some() {
            continue;
        }
        let pending = std::rc::Rc::new(());
        header.pending = std::rc::Rc::downgrade(&pending);
        let template = header.template;
        cx.spawn(TaskScope::QuitScoped, "keys.header", move |core| {
            Box::pin(async move {
                if let Ok(text) =
                    core.read(|r| KeyNames::live(r, &core, view).substitute(template).into_owned())
                {
                    let _ = core.update(|cx| {
                        if BindingContext::capture(cx.editor(), view) == context {
                            replace(cx, buffer, template, text, context);
                        }
                        drop(pending);
                    });
                }
            })
        });
    }
}

fn replace(cx: &mut Cx<'_>, buffer: BufferId, template: &str, next: String, context: Option<BindingContext>) {
    let ed = cx.editor();
    // An edit session may have started since the labels were looked up.
    if editable::is_editing(ed, buffer) {
        return;
    }
    ed.flush(buffer);
    let Some(b) = ed.buffers.get_mut(buffer) else {
        return;
    };
    let Some(header) = b.ext.get_mut::<Header>() else {
        return;
    };
    if header.template != template || !b.flags.contains(BufferFlags::READ_ONLY) {
        return;
    }
    if next == header.shown {
        header.context = context;
        return;
    }
    let Some(header) = b.ext.get::<Header>() else {
        return;
    };
    let text = b.text();
    let last = header.line + template.lines().count().saturating_sub(1) as u32;
    let range = text.line_range(header.line).start..text.line_range(last).end;
    if text.slice(range.clone()).to_cow() != header.shown {
        return;
    }
    let changed = cx
        .edit_with(buffer, Origin::Provider, Caps::WRITABLE | Caps::NO_UNDO)
        .and_then(|mut tx| tx.replace(range, &next));
    if changed.is_ok()
        && let Some(header) = cx
            .editor()
            .buffers
            .get_mut(buffer)
            .and_then(|b| b.ext.get_mut::<Header>())
    {
        header.shown = next;
        header.context = context;
    }
}
