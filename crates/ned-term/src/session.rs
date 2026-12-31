// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Restore a fresh shell. Offer the recorded command as input only at a confirmed prompt.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use ned_base::BufferId;
use ned_core::Editor;
use ned_core::buffer::Buffer;
use ned_core::cx::AsyncCx;
use ned_core::option::store;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::session::RESUME_AGENTS;
use ned_core::session::recipe::{
    self, BufferRecipe, RestoreFuture, Restoring, Saver, text_field, validate_argv,
};
use ned_platform::remote::{process, wsl};
use serde_json::{Value as Json, json};

use crate::manager::{self, Placement, Restored, TermKind, TermSpec};

pub const KIND: &str = "terminal";

fn claims(ed: &Editor, b: &Buffer) -> bool {
    manager::entry(ed, b.id).is_some_and(|e| !matches!(e.spec.kind, TermKind::AsyncShell | TermKind::Login))
}

fn words(argv: &[OsString]) -> Option<Vec<String>> {
    argv.iter().map(|w| w.to_str().map(str::to_owned)).collect()
}

fn save(ed: &Editor, b: BufferId) -> Option<Json> {
    let entry = manager::entry(ed, b)?;
    let buffer = ed.buffers.get(b)?;
    let launch = buffer.ext.get::<manager::LaunchProject>()?;
    let quake = crate::placement::quake_root(ed, b);
    let (program, agent) = match &entry.spec.kind {
        TermKind::Shell => ("shell", None),
        TermKind::Command => ("command", None),
        TermKind::Agent(manifest) => ("agent", Some(manifest.to_string())),
        TermKind::AsyncShell | TermKind::Login => return None,
    };
    let argv = match entry.spec.kind {
        TermKind::Shell => Vec::new(),
        _ => words(&entry.spec.argv).unwrap_or_default(),
    };
    let mut data = json!({
        "cwd": buffer.dir.to_string_lossy(),
        "title": entry.title.as_deref(),
        "name": &*entry.spec.name,
        "project": quake.unwrap_or(&launch.root).to_string_lossy(),
        "destination": launch.destination.as_deref(),
        "program": program,
        "agent": agent,
        "argv": argv,
    });
    if quake.is_some() {
        data["quake"] = Json::Bool(true);
    }
    if is_wsl_shell(&entry.spec, &buffer.dir) {
        data["wsl_shell"] = Json::Bool(true);
    }
    Some(data)
}

fn is_wsl_shell(spec: &TermSpec, dir: &Path) -> bool {
    spec.kind == TermKind::Shell && spec.argv == process::login_shell() && wsl::distro_of(dir).is_some()
}

/// An explicit WSL login shell must survive changes to `wsl.run_inside`.
fn restored_spec(data: &Json, name: Arc<str>, cwd: PathBuf) -> TermSpec {
    let mut spec = manager::shell_spec(name, cwd, Placement::Hidden);
    if data.get("wsl_shell").and_then(Json::as_bool) == Some(true) {
        spec.argv = process::login_shell();
    }
    spec
}

/// Dropping a word would offer a different command.
fn recorded_argv(data: &Json) -> Option<Vec<String>> {
    data.get("argv")?
        .as_array()?
        .iter()
        .map(|w| w.as_str().map(str::to_owned))
        .collect::<Option<Vec<_>>>()
        .filter(|argv| !argv.is_empty())
}

fn resume_agents(ed: &Editor) -> bool {
    ed.reg
        .options
        .id(RESUME_AGENTS.name)
        .and_then(|id| store::value(ed, id, None, None).as_bool())
        .unwrap_or_else(RESUME_AGENTS.default)
}

/// An ordinary shell can own the "quake" send destination instead of the toggle shell.
fn quake_project(data: &Json) -> Option<&Path> {
    if data.get("quake").and_then(Json::as_bool) != Some(true) || text_field(data, "program") != Some("shell")
    {
        return None;
    }
    text_field(data, "project").map(Path::new)
}

pub(crate) fn saved_quake(ed: &Editor, root: &Path) -> Option<BufferId> {
    ed.buffers.iter().find_map(|(b, _)| {
        let saved = ned_core::session::restore::placeholder_entry(ed, b)?;
        (saved.kind == KIND && quake_project(&saved.data) == Some(root)).then_some(b)
    })
}

/// Agent sessions fall back here when they have no resume command.
pub fn restore(core: AsyncCx, what: Restoring) -> RestoreFuture {
    Box::pin(async move {
        let cwd = text_field(&what.data, "cwd")
            .map(PathBuf::from)
            .filter(|d| ned_platform::fs::ssh::is_absolute(d))
            .ok_or("no directory recorded")?;
        match crate::remote::path_kind(&cwd, core.services().vfs.stat(&cwd).await)? {
            Some(ned_platform::fs::FileKind::Dir) => {}
            Some(_) => return Err(format!("not a directory: {}", cwd.display())),
            None => return Err(format!("directory vanished: {}", cwd.display())),
        }
        let name: Arc<str> = Arc::from(text_field(&what.data, "name").unwrap_or("shell"));
        let agent = text_field(&what.data, "program") == Some("agent");
        let suggestion = recorded_argv(&what.data).filter(|argv| validate_argv(argv).is_ok());
        let spec = restored_spec(&what.data, name, cwd);
        // A restored shell can start before the background script installation finishes.
        if spec.integrates(&spec.job_dir()) {
            crate::shell_integration::scripts_ready(&core).await;
        }
        // The manager queues the saved history before spawning the shell so it appears above the prompt.
        let history = crate::scrollback::restored_rows(&core, &what.data).await;
        core.update(move |cx| {
            let restored = Restored {
                history: history.unwrap_or_default(),
                suggestion: suggestion.filter(|_| !agent || resume_agents(cx.editor())),
            };
            let b = manager::restore(cx, spec, &what, restored).map_err(|err| err.to_string())?;
            if let Some(root) = quake_project(&what.data) {
                crate::placement::remember_quake(cx.editor(), root.to_path_buf(), b);
            }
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
    fn a_wsl_shell_comes_back_as_that_shell() {
        // Register WSL explicitly so the test can parse `/wsl:` on other systems.
        ned_platform::fs::ssh::register_method(wsl::METHOD);
        let dir = PathBuf::from("/wsl:ned-build:/tmp/p");
        let mut spec = manager::shell_spec(Arc::from("ned-build"), dir.clone(), Placement::Window);
        assert!(
            !is_wsl_shell(&spec, &dir),
            "the user's shell, on the side wsl.run_inside says"
        );
        spec.argv = process::login_shell();
        assert!(!spec.integrates(&spec.job_dir()));
        assert!(is_wsl_shell(&spec, &dir), "terminal.new_wsl's");
        assert!(
            !is_wsl_shell(&spec, Path::new("/ssh:u@h:/tmp")),
            "a host's login shell is its own"
        );
        let saved = json!({ "cwd": dir.to_string_lossy(), "wsl_shell": true });
        assert_eq!(
            restored_spec(&saved, Arc::from("ned-build"), dir.clone()).argv,
            process::login_shell()
        );
        let remote = manager::shell_spec(
            Arc::from("remote"),
            PathBuf::from("/ssh:u@h:/tmp"),
            Placement::Window,
        );
        assert!(!remote.integrates(&remote.job_dir()));
        let plain = json!({ "cwd": dir.to_string_lossy() });
        assert!(restored_spec(&plain, Arc::from("shell"), dir).argv.is_empty());
    }
}
