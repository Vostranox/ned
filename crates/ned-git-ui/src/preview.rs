// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Build Git menu previews with the command's own arguments when possible.
//! Use templates for the rest. Prompts may change the final command.

use std::ffi::OsString;
use std::sync::Arc;

use ned_core::Editor;
use ned_core::menu;
use ned_core::registry::{RegisterError, Registrar};
use ned_git::RepoHandle;

use crate::commit;
use crate::git_lines;
use crate::log;
use crate::menus;
use crate::remote;
use crate::sections;
use crate::suffixes;

pub(crate) fn command_lines(ed: &Editor, name: &str, args: &[String]) -> Option<Vec<String>> {
    let none = menus::MenuContext::default();
    let ctx = menus::shown_context(ed).unwrap_or(&none);
    let argvs = argvs(ed, name, args, ctx)?;
    Some(argvs.iter().map(|argv| line(argv)).collect())
}

fn argvs(ed: &Editor, name: &str, args: &[String], ctx: &menus::MenuContext) -> Option<Vec<Vec<OsString>>> {
    if let Some(op) = remote::preview_op(name, args, ctx) {
        return Some(vec![op.invocation().args().to_vec()]);
    }
    if name == "git.stash_push" {
        let argv = suffixes::stash_push_op(args).invocation().args().to_vec();
        return Some(vec![argv]);
    }
    let replay_editor = args.iter().any(|a| a.starts_with("--reedit-message="))
        && acted_on(ed).is_some_and(|repo| crate::rebase::editor_env(ed, &repo).is_some());
    commit::preview(name, args, replay_editor)
}

/// Leave prompt placeholders like `<remote>` unquoted in the preview.
fn line(argv: &[OsString]) -> String {
    let words: Vec<String> = argv
        .iter()
        .map(|a| {
            let a = a.to_string_lossy();
            if a.contains('<') {
                a.into_owned()
            } else {
                git_lines::quoted(&a)
            }
        })
        .collect();
    words.join(" ")
}

/// Uppercase words in templates are placeholders except for refs like `HEAD` and `FETCH_HEAD`.
fn placeholders(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(start) = rest.find(|c: char| c.is_ascii_uppercase()) {
        let (before, word) = rest.split_at(start);
        out.push_str(before);
        let end = word
            .find(|c: char| !(c.is_ascii_uppercase() || c == '_'))
            .unwrap_or(word.len());
        let (caps, after) = word.split_at(end);
        let joined = |c: Option<char>| c.is_some_and(|c| c.is_ascii_alphanumeric());
        let bare = !joined(before.chars().next_back()) && !joined(after.chars().next());
        if bare && caps.len() > 1 && !caps.ends_with("HEAD") {
            out.push_str(&format!("<{}>", caps.to_ascii_lowercase()));
        } else {
            out.push_str(caps);
        }
        rest = after;
    }
    out.push_str(rest);
    out
}

fn command_line(ed: &Editor, menu: &str, name: &str, _key: &str, args: &[Arc<str>]) -> Option<String> {
    if !menus::is_git_menu(menu) {
        return None;
    }
    let open = menu::engine::top_for_help(ed)?;
    let mut args = args.to_vec();
    if let Err(err) = crate::arguments::for_editor(ed, &open.spec, name, &mut args) {
        return Some(err.to_string());
    }
    let args: Vec<String> = crate::arguments::shortcut_args(menu, name)
        .unwrap_or_else(|| args.iter().map(ToString::to_string).collect());
    // Read-only log commands have no git_lines entry.
    if let Some(argv) = log::preview(name, &args, acted_on(ed).map(|repo| repo.snapshot()).as_deref()) {
        return Some(format!("git {}", line(&argv)));
    }
    git_lines::menu_of(name)?;
    if let Some(lines) = command_lines(ed, name, &args) {
        let lines: Vec<String> = lines.iter().map(|l| format!("git {l}")).collect();
        return Some(lines.join(" && "));
    }
    let lines = git_lines::lines(name, &args)?;
    let first = lines.first()?;
    let first = first.split("  (").next().unwrap_or(first);
    let more = if lines.len() > 1 { " …" } else { "" };
    Some(format!("{}{more}", placeholders(first)))
}

/// Menus leave focus on the window their actions run in.
fn acted_on(ed: &Editor) -> Option<RepoHandle> {
    let view = ed.focused_frame().and_then(|frame| ed.focused_view(frame))?;
    sections::repo_of(ed, ed.views.get(view)?.buffer)
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    menu::define_preview(reg, command_line);
    Ok(())
}
