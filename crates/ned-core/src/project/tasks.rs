// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Show the command before running a trusted task. File changes invalidate an open picker's selection.

use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::PromptId;
use smallvec::smallvec;

use crate::command::StaticPlace;
use crate::command::args::{ArgSpec, ArgValue, Args, Choice, SourceSpec};
use crate::command::def::{CmdError, CmdResult, CommandDef, Handler};
use crate::command::dispatch::run_nested;
use crate::command::invocation::{Invocation, InvokeOrigin, Prefix};
use crate::cx::AsyncCx;
use crate::keymap::map;
use crate::option::opt;
use crate::project::ask::{self, Use};
use crate::project::config::{self, CONFIG_FILE, Policy, ProjectFiles, Task};
use crate::prompt::annotation::Field;
use crate::prompt::{Asker, CANDIDATES_MAP, ask_with_map_and_default, buffer, history};
use crate::registry::{RegisterError, Registrar};
use crate::value::Value;

crate::declare_options! {
    /// Whether picking a task in `project.run_task` opens the compile prompt with its command, to edit
    /// before `\<prompt>\[prompt.submit]` runs it, rather than running it at once. `\<picker:tasks>\[project.run_task_alternate]` in the task picker does the other: with
    /// this on, it runs the current task at once. In the `inline` layout (`prompt.layout`,
    /// `prompt.command_layouts`), whose picker shows no commands, a pick always opens the compile prompt.
    pub RUN_TASK_EDIT: bool = "project.run_task_edit", default false, scopes GLOBAL, flags PERSIST,
        example true;
}

const COMPILE: &str = "compile.project";

const SUBMIT: &str = "prompt.submit_input";

pub const TASKS_MAP: &str = "picker:tasks";

#[derive(Default)]
struct Alternate(Option<PromptId>);

/// Direct runs share the history read by `ned-compile`'s prompt.
pub const COMPILE_HISTORY: &str = "compile";

pub fn compile_args(files: &ProjectFiles, task: &Task, edit: bool) -> Args {
    let dir = match &task.dir {
        Some(dir) => crate::project::root::normalize(&files.root.join(dir)),
        None => files.root.clone(),
    };
    let key = if edit { "input" } else { "command" };
    let table = BTreeMap::from([(Arc::from(key), Value::Str(Arc::clone(&task.cmd)))]);
    Args(smallvec![
        ArgValue::Value(Value::Map(Rc::new(table))),
        ArgValue::Path(dir)
    ])
}

fn labels(tasks: &[Task]) -> Vec<Arc<str>> {
    let mut used = std::collections::HashSet::new();
    tasks
        .iter()
        .enumerate()
        .map(|(i, task)| {
            let mut label = Arc::clone(&task.name);
            if !used.insert(Arc::clone(&label)) {
                let mut n = i + 1;
                loop {
                    label = Arc::from(format!("{} ({n})", task.name));
                    if !tasks.iter().any(|t| t.name == label) && used.insert(Arc::clone(&label)) {
                        break;
                    }
                    n += 1;
                }
            }
            label
        })
        .collect()
}

fn choices(files: &ProjectFiles, tasks: &[Task], labels: &[Arc<str>]) -> SourceSpec {
    let file = files.root.join(CONFIG_FILE);
    let choices = tasks.iter().zip(labels).map(|(task, label)| {
        let choice = Choice::new(Arc::clone(label), [Field::value(Arc::clone(&task.cmd), 0)]);
        match task.lines {
            Some(lines) => choice.with_lines(file.clone(), lines),
            None => choice,
        }
    });
    SourceSpec::Annotated(choices.collect())
}

fn run_task(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let root = config::project_here(&core, &inv).await?;
        config::load(&core, &root).await?;
        ask::settled(&core, &root.dir, Use::Tasks).await?;
        // A question may have stood while the files changed.
        let (files, name, allowed) = core.read(|r| {
            let ed = r.editor();
            inv.cancel.check()?;
            let files = config::files(ed, &root.dir).ok_or(CmdError::Cancelled)?;
            let name = config::name(ed, &files);
            let allowed = config::tasks_apply(ed, &files);
            if !allowed {
                if !config::is_current(ed, &files) {
                    return Err(CmdError::Cancelled);
                }
                if files.parsed().is_some() && config::policy(ed) != Policy::Off {
                    return Err(CmdError::user(format!(
                        "The {CONFIG_FILE} of {name} is not trusted; \\[project.trust] trusts it"
                    )));
                }
            }
            Ok((files, name, allowed))
        })??;
        let tasks = if allowed { files.tasks() } else { &[] };
        let first = tasks
            .first()
            .ok_or_else(|| CmdError::user(format!("{name} has no tasks (.ned/project.toml)")))?;
        let labels = labels(tasks);
        let spec = ArgSpec::Choose {
            prompt: Arc::from(format!("Task of {name} (default {}): ", first.name)),
            source: choices(&files, tasks, &labels),
        };
        let asker = Asker::of(&inv);
        core.update(|cx| cx.editor().ext.get_or_default::<Alternate>().0 = None)?;
        let (answer, commands_shown) =
            ask_with_map_and_default(&core, asker, &spec, TASKS_MAP, &first.name).await?;
        let ArgValue::Text(chosen) = answer else {
            return Ok(());
        };
        let task = labels
            .iter()
            .position(|label| label == &chosen)
            .and_then(|index| tasks.get(index))
            .unwrap_or(first);
        let (compile, edit) = core.update(|cx| {
            let ed = cx.editor();
            let alternate = ed.ext.get_or_default::<Alternate>().0.take().is_some();
            inv.cancel.check()?;
            if !config::tasks_apply(ed, &files) {
                return Err(CmdError::Cancelled);
            }
            let edit = opt(ed, RUN_TASK_EDIT, inv.buffer, inv.view);
            let id = ed.reg.commands.id(COMPILE);
            // Both actions show the command first when the picker hid it.
            Ok((id, edit != alternate || !commands_shown))
        })??;
        let compile = compile.ok_or_else(|| CmdError::user(format!("{COMPILE} is not available")))?;
        // Tasks ignore the prefix. A universal prefix would make `compile.project` run in a terminal.
        let inv = Invocation {
            prefix: Prefix::None,
            ..inv
        };
        run_nested(
            &core,
            &inv,
            compile,
            InvokeOrigin::Lua,
            Some(compile_args(&files, task, edit)),
        )
        .await?;
        // Direct runs join the history after they start, so quitting an earlier question adds nothing.
        if !edit {
            core.update(|cx| history::add_once(cx, COMPILE_HISTORY, &task.cmd))?;
        }
        Ok(())
    })
}

fn run_alternate(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let (picker, submit) = core.update(|cx| {
            let ed = cx.editor();
            let picker = buffer::prompt_of(ed, &inv).ok_or_else(buffer::not_in_prompt)?;
            let submit = ed.reg.commands.id(SUBMIT);
            let submit = submit.ok_or_else(|| CmdError::user(format!("{SUBMIT} is not available")))?;
            ed.ext.get_or_default::<Alternate>().0 = Some(picker);
            Ok::<_, CmdError>((picker, submit))
        })??;
        let submitted = run_nested(&core, &inv, submit, InvokeOrigin::Key, None).await;
        // If the picker refused the answer, its next `\[prompt.submit_input]` uses the usual action.
        core.update(|cx| {
            let ed = cx.editor();
            if ed.prompts.get(picker).is_some() {
                let alternate = ed.ext.get_or_default::<Alternate>();
                alternate.0 = alternate.0.filter(|p| *p != picker);
            }
        })?;
        submitted
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    reg.command(CommandDef::anywhere(
        "project.run_task",
        "Pick a task of the project (.ned/project.toml, once trusted) and run it as a compilation; \\<picker:tasks>\\[project.run_task_alternate] in \
         the picker, project.run_task_edit, or the `inline` layout, which shows no commands, opens the \
         compile prompt with its command instead.",
        Handler::Async(run_task),
    ))?;
    reg.command(CommandDef::at(
        StaticPlace::States(&["picker:tasks"]),
        "project.run_task_alternate",
        "In the task picker of `project.run_task` (`\\<picker:tasks>\\[project.run_task_alternate]`): run the highlighted task the other way from \
         `\\[prompt.submit]`. By default `\\[prompt.submit]` runs a task at once and `\\[project.run_task_alternate]` opens its command in the compile prompt to \
         edit first; `project.run_task_edit = true` swaps them. Where the picker hides the tasks' commands, both open \
         the compile prompt, which shows them.",
        Handler::Async(run_alternate),
    ))?;
    let candidates = reg.keymap(CANDIDATES_MAP);
    map::define(
        reg,
        TASKS_MAP,
        Some(Arc::from(
            "The task picker of `project.run_task`, over the candidates' keys: `\\<picker:tasks>\\[project.run_task_alternate]` runs the highlighted \
             task the other way from `\\[prompt.submit]` (`project.run_task_alternate`).",
        )),
        Some(&[candidates]),
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    #[test]
    fn a_picked_task_runs_or_fills_the_prompt_in_its_directory() {
        let files = ProjectFiles {
            root: Path::new("/p").join(ned_platform::test_tools::not_unicode("src", "")),
            ..ProjectFiles::default()
        };
        let task = Task {
            name: Arc::from("build"),
            cmd: Arc::from("make -k"),
            dir: Some("./sub/../build".into()),
            lines: None,
        };
        for (edit, filled, absent) in [(false, "command", "input"), (true, "input", "command")] {
            let Args(args) = compile_args(&files, &task, edit);
            let [ArgValue::Value(Value::Map(map)), ArgValue::Path(dir)] = args.as_slice() else {
                panic!("expected a table and a path: {args:?}");
            };
            assert_eq!(*dir, files.root.join("build"));
            assert_eq!(map.get(filled).and_then(Value::as_str), Some("make -k"));
            assert!(map.get(absent).is_none(), "{filled} alone holds the task");
        }
    }
}
