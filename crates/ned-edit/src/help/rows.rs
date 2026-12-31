// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Visit help rows exported by `ned-complete` using the selected window's context.

use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, ItemKey};
use ned_core::AsyncCx;
use ned_core::command::{CmdError, CmdResult};
use ned_core::list::{HELP_BEHAVIOR, ListBehavior, Target, Visit, define_named_behavior, target};
use ned_core::registry::{RegisterError, Registrar};

use super::describe::target_page;
use super::pages::{self, Again, Showing};

struct HelpRows;

impl ListBehavior for HelpRows {
    fn visit(
        &self,
        cx: AsyncCx,
        buf: BufferId,
        item: ItemKey,
        how: Visit,
    ) -> LocalBoxFuture<'static, CmdResult> {
        Box::pin(async move {
            let (page, view, in_list) = cx
                .read(|r| {
                    let ed = r.editor();
                    let page = match &ed.buffers.get(buf)?.items.get(item)?.target {
                        Some(Target::Help(page)) => page.clone(),
                        _ => return None,
                    };
                    let view = target::selected_window(ed).unwrap_or_default();
                    let in_list = ed.views.get(view).is_some_and(|v| v.buffer == buf);
                    Some((page, view, in_list))
                })?
                .ok_or_else(|| CmdError::user("No help page here"))?;
            let showing = match how {
                Visit::Here if in_list => Showing::ByRules,
                // A locus walk from another window should leave the list in place.
                Visit::Here => Showing::In(view),
                Visit::Other => Showing::BesideList { select: true },
                Visit::Preview => Showing::BesideList { select: false },
            };
            let name = Arc::clone(&page.name);
            let missing = move || CmdError::user(format!("Nothing is named {name}"));
            let again: Again = Rc::new(move |core| target_page(core, &page, view));
            pages::show_made_as(&cx, view, again, missing, showing)
        })
    }
}

/// `ned-complete` looks up this behavior by name when exporting help rows.
pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    define_named_behavior(reg, HELP_BEHAVIOR, Rc::new(HelpRows));
    Ok(())
}
