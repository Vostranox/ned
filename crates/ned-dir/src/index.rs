// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::collections::BTreeMap;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_core::command::dispatch::run_nested;
use ned_core::command::{ArgValue, Args, CmdResult, Invocation, InvokeOrigin, StaticPlace};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::value::Value;
use ned_core::{AsyncCx, CmdError};
use smallvec::smallvec;

use crate::{buffer, marks};

fn index_marked(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let (buf, files) = core.update(|cx| marks::chosen(cx, &inv))??;
        let (dir, command) = core.read(|r| {
            let ed = r.editor();
            let dir = buffer::state(ed, buf).map(|d| d.root.clone()).unwrap_or_default();
            (dir, ed.reg.commands.id("index.files"))
        })?;
        let command = command.ok_or_else(|| CmdError::user("index.files is not available"))?;
        let text = |path: &Path| Value::Str(Arc::from(ned_platform::path::shown(path).as_ref()));
        let table: BTreeMap<Arc<str>, Value> = [
            (
                "paths",
                Value::List(files.iter().map(|f| text(&f.path)).collect()),
            ),
            ("dir", text(&dir)),
        ]
        .into_iter()
        .map(|(key, value)| (Arc::from(key), value))
        .collect();
        let args = Args(smallvec![ArgValue::Value(Value::Map(Rc::new(table)))]);
        run_nested(&core, &inv, command, InvokeOrigin::Lua, Some(args)).await
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    buffer::define(
        reg,
        StaticPlace::Modes(&["dir"]),
        &[(
            "dir.index_marked",
            "In a directory listing (`dir.open`): index the definitions of the marked files (or the file at point) as \
             the project's indexed files.",
            index_marked,
        )],
    )
}
