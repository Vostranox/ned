// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Filtering leaves entries and marks intact. Operations skip omitted files.

use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, ViewId};
use ned_core::command::{Args, CmdResult, Invocation, StaticPlace};
use ned_core::option::opt;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::value::Value;
use ned_core::{AsyncCx, CmdError, Cx, Editor};
use ned_search::regex::{CaseMode, Context, Matcher, Pattern, Syntax};

use crate::buffer::{self, here, rerender, state, state_mut};
use crate::listing::Entry;

const OMIT_FILES: &str = r"\`[.]?#\|\`[.][.]?\'";

/// A suffix such as `.git/` cannot match a file name.
const OMIT_EXTENSIONS: &[&str] = &[
    ".o", "~", ".bin", ".lbin", ".so", ".a", ".ln", ".blg", ".bbl", ".elc", ".lof", ".glo", ".idx", ".lot",
    ".fmt", ".tfm", ".class", ".fas", ".lib", ".mem", ".x86f", ".sparcf", ".dfsl", ".pfsl", ".d64fsl",
    ".p64fsl", ".lx64fsl", ".lx32fsl", ".dx64fsl", ".dx32fsl", ".fx64fsl", ".fx32fsl", ".sx64fsl",
    ".sx32fsl", ".wx64fsl", ".wx32fsl", ".fasl", ".ufsl", ".fsl", ".dxl", ".lo", ".la", ".gmo", ".mo",
    ".toc", ".aux", ".cp", ".fn", ".ky", ".pg", ".tp", ".vr", ".cps", ".fns", ".kys", ".pgs", ".tps", ".vrs",
    ".pyc", ".pyo",
];

#[derive(Debug)]
pub struct Omit {
    files: Matcher,
    extensions: Vec<Arc<str>>,
}

impl Omit {
    fn configured(ed: &Editor) -> Result<Arc<Self>, CmdError> {
        let regexp = opt(ed, OMIT, BufferId::default(), ViewId::default());
        let files = Pattern::compile(&regexp, Syntax::Emacs, CaseMode::Exact, Context::Picker)
            .and_then(|p| p.matcher())
            .map_err(|e| CmdError::user(e.to_string()))?;
        let extensions = opt(ed, OMIT_EXT, BufferId::default(), ViewId::default());
        Ok(Arc::new(Omit { files, extensions }))
    }

    pub fn hides(&self, entry: &Entry) -> bool {
        let name = entry.ls.name.rsplit('/').next().unwrap_or(&entry.ls.name);
        self.files.is_match(name.as_bytes()).unwrap_or(false)
            || self.extensions.iter().any(|ext| name.ends_with(&**ext))
    }
}

ned_core::declare_options! {
    /// The names the omit mode hides (`dir.omit_mode`, `\<dir>\[dir.omit_mode]`): an Emacs regexp matched against each
    /// file's name (the default hides `#auto-save#` and `.#lock` files, `.` and `..`).
    pub OMIT: Arc<str> = "dir.omit_files", default Arc::from(OMIT_FILES), scopes GLOBAL, flags PERSIST,
        example Arc::from(r"\`[.]?#\|\`[.][.]?\'\|\.pyc\'"), apply rules_changed;
    /// The endings of the names the omit mode hides besides `dir.omit_files`.
    pub OMIT_EXT: Vec<Arc<str>> = "dir.omit_extensions",
        default OMIT_EXTENSIONS.iter().map(|e| Arc::from(*e)).collect(), scopes GLOBAL, flags PERSIST,
        example vec![Arc::from(".o"), Arc::from("~"), Arc::from(".pyc")], apply rules_changed;
}

fn rules_changed(cx: &mut Cx<'_>, _: &[Value]) -> Result<Value, CmdError> {
    // Validate even when no listing is omitting files. Both options are global.
    let omit = Omit::configured(cx.editor())?;
    let active: Vec<_> = buffer::all(cx.editor())
        .filter_map(|(buf, d)| d.omit.is_some().then_some(buf))
        .collect();
    for buf in active {
        if let Some(d) = state_mut(cx.editor(), buf) {
            d.omit = Some(Arc::clone(&omit));
            rerender(cx, buf);
        }
    }
    Ok(Value::Nil)
}

fn omit_mode(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        core.update(|cx| {
            let (buf, _) = here(cx, &inv)?;
            let ed = cx.editor();
            let on = state(ed, buf).is_some_and(|d| d.omit.is_some());
            let omit = if on { None } else { Some(Omit::configured(ed)?) };
            let d = state_mut(ed, buf).ok_or_else(buffer::not_listing)?;
            d.omit = omit;
            d.report_omit = !on;
            if on {
                ed.message("Omitting files: disabled");
            }
            rerender(cx, buf);
            Ok(())
        })?
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    buffer::define(
        reg,
        StaticPlace::Modes(&["dir"]),
        &[(
            "dir.omit_mode",
            "In a directory listing (`dir.open`): hide the files whose names dir.omit_files matches or end in \
             dir.omit_extensions, or show them again.",
            omit_mode,
        )],
    )
}
