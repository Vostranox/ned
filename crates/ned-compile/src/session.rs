// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Restore compilation requests without output. Restoring a session must never run a command.

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use ned_base::BufferId;
use ned_core::Editor;
use ned_core::buffer::Buffer;
use ned_core::cx::AsyncCx;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::session::recipe::{self, BufferRecipe, RestoreFuture, Restoring, Saver, text_field};
use ned_text::HistoryPolicy;
use serde_json::{Value as Json, json};

use crate::buffer::{self, COMPILATION_MODE, OutputSpec};
use crate::header::{self, State};
use crate::request::CompileRequest;
use crate::run;

pub const KIND: &str = "compile";

fn request_of(ed: &Editor, b: BufferId) -> Option<CompileRequest> {
    run::last_request(ed, b)
}

fn claims(ed: &Editor, b: &Buffer) -> bool {
    request_of(ed, b.id).is_some()
}

/// Keep ordinary paths as strings. Each non-Unicode path needs its own recipe's exact field.
fn saved_path(path: &Path) -> Json {
    if let Some(text) = path.to_str() {
        return Json::from(text);
    }
    let mut data = json!({});
    recipe::record_path(&mut data, "path", path);
    data
}

fn read_path(data: &Json) -> Option<PathBuf> {
    data.as_str()
        .map(PathBuf::from)
        .or_else(|| recipe::recorded_file(data))
}

/// A restored terminal command still needs confirmation if the user never accepted it.
fn save(ed: &Editor, b: BufferId) -> Option<Json> {
    let request = request_of(ed, b)?;
    let mut data = json!({
        "cmd": &*request.command,
        "destination": &*request.buffer,
    });
    if &*request.mode != COMPILATION_MODE {
        data["mode"] = json!(&*request.mode);
    }
    data["dir"] = saved_path(&request.dir);
    data["project"] = request.project.as_deref().map_or(Json::Null, saved_path);
    if request.profile == Some(ned_proc::PtyProfile::Dumb) {
        data["profile"] = json!("dumb");
    }
    if request.unconfirmed {
        data["unconfirmed"] = json!(true);
    }
    Some(data)
}

fn restore(core: AsyncCx, what: Restoring) -> RestoreFuture {
    Box::pin(async move {
        let command = text_field(&what.data, "cmd")
            .ok_or("no command recorded")?
            .to_owned();
        let dir = read_path(&what.data["dir"])
            .filter(|d| ned_platform::fs::ssh::is_absolute(d))
            .ok_or("no directory recorded")?;
        let destination = text_field(&what.data, "destination").map_or(what.name, Arc::from);
        core.update(move |cx| {
            // Older sessions saved even the default mode. Keep the request if its mode is gone.
            let mode: Arc<str> = text_field(&what.data, "mode")
                .filter(|name| buffer::output_mode(cx.editor(), name).is_ok())
                .unwrap_or(COMPILATION_MODE)
                .into();
            let (text, status_at) = header::text(&command, &dir, State::NotRun);
            let spec = OutputSpec {
                name: Arc::clone(&destination),
                dir: dir.clone(),
                mode: Arc::clone(&mode),
                rules: None,
                header: Some(Arc::from(text)),
                history: HistoryPolicy::None,
            };
            let project = read_path(&what.data["project"]);
            let b = buffer::create_in(cx, spec, None, project.clone()).map_err(|err| err.to_string())?;
            let request = CompileRequest {
                mode,
                project,
                profile: text_field(&what.data, "profile")
                    .filter(|p| *p == "dumb")
                    .map(|_| ned_proc::PtyProfile::Dumb),
                unconfirmed: what.data.get("unconfirmed").and_then(Json::as_bool) == Some(true),
                ..CompileRequest::new(&command, dir, &destination)
            };
            run::remember(cx.editor(), b, request);
            header::show(cx, b, status_at, State::NotRun);
            Ok(b)
        })
        .map_err(|err| err.to_string())?
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    recipe::define(
        reg,
        BufferRecipe {
            kind: Arc::from(KIND),
            // Grep inherits this recipe and records its own mode.
            priority: 0,
            claims: Rc::new(claims),
            save: Saver::Rust(Rc::new(save)),
            restore: Rc::new(restore),
        },
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_recipe_keeps_both_non_unicode_paths() {
        let mut h = ned_app::headless::Harness::new(Default::default()).unwrap();
        let root = h
            .fixture()
            .dir()
            .join(ned_platform::test_tools::not_unicode("p", ""));
        let dir = root.join("build");
        h.update(|cx| {
            let ed = cx.editor();
            let b = ed.buffers.by_name("scratch").unwrap();
            let mut request = CompileRequest::new("make", dir.clone(), "log");
            request.project = Some(root.clone());
            run::remember(ed, b, request);
            let data = save(ed, b).unwrap();
            assert_eq!(read_path(&data["dir"]), Some(dir));
            assert_eq!(read_path(&data["project"]), Some(root));
        });
    }
}
