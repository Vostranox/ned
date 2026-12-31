// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Lua bindings for `ned.git`. Checkpoints use the user's session. Pruning waits
//! for the next agent checkpoint or `checkpoint.create`.

use std::path::Path;
use std::sync::Arc;

use ned_core::AsyncCx;
use ned_core::registry::{RegisterError, Registrar};
use ned_git::checkpoint::USER_SESSION;
use ned_git::cli::Invocation;
use ned_git::parse::diff::DiffSet;
use ned_git::repo::class::Classes;
use ned_git::{RepoHandle, RepoSnapshot, Scopes, WriteOp};
use ned_lua::LuaModule;
use ned_lua::error::from_kinded;
use ned_lua::mlua::{self, Lua, Table, UserData, UserDataFields, UserDataMethods};
use ned_lua::module::{cancellable, task_cancel};

use crate::process_buffer::{self, GitRun};
use crate::sections;

const STUBS: &str = r#"
class ned.GitRepo -- A git worktree, opened by `ned.git.repo`.
field ned.GitRepo.root: string -- The worktree's top level.
fn ned.GitRepo:status(): {generation: integer, writes: integer, branch?: string, busy: boolean, untracked: string[], unstaged: string[], staged: string[], stashes: integer, error?: string} -- The newest snapshot, summarised.
afn ned.GitRepo:refresh(): integer -- Reads the repository again; the generation of the snapshot read.
afn ned.GitRepo:run(argv: string[], opts?: {class?: "read"|"read_index"}): {code?: integer, stdout: string, stderr: string} -- Runs a read (`git ARGV`) on the Read lane.
afn ned.GitRepo:write(argv: string[], opts?: {scope?: string[]}): integer -- Runs a write on the Write lane, logged in the process buffer; `scope` names what it changes ("index", "worktree", "refs", "config", "sequencer"; by default the index, the work tree and the refs). Its write number.
afn ned.GitRepo:checkpoint(label: string): string -- Takes a checkpoint of the worktree (every file, untracked ones included, the index untouched) under the user's session; its ref.
afn ned.git.repo(path: string): ned.GitRepo -- The repository containing `path`.
"#;

struct GitModule;

impl LuaModule for GitModule {
    fn name(&self) -> &'static str {
        "git"
    }

    fn build(&self, lua: &Lua, table: &Table) -> mlua::Result<()> {
        let repo = lua.create_async_function(|lua, path: String| async move {
            let core = door(&lua)?;
            let repo = sections::repo(&core, Path::new(&path))
                .await
                .map_err(from_kinded)?;
            Ok(GitRepo(repo))
        })?;
        table.set("repo", repo)
    }

    fn stubs(&self) -> &'static str {
        STUBS
    }
}

struct GitRepo(RepoHandle);

impl UserData for GitRepo {
    fn add_fields<F: UserDataFields<Self>>(fields: &mut F) {
        fields.add_field_method_get("root", |_, this| {
            Ok(this.0.paths().worktree.to_string_lossy().into_owned())
        });
    }

    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("status", |lua, this, ()| status(lua, &this.0.snapshot()));
        methods.add_async_method("refresh", |_, this, ()| async move {
            let snapshot = this
                .0
                .refreshed(Scopes::all())
                .await
                .map_err(sections::git_error)
                .map_err(from_kinded)?;
            Ok(snapshot.generation.0)
        });
        methods.add_async_method(
            "run",
            |lua, this, (argv, opts): (Vec<String>, Option<Table>)| async move {
                let class = opts
                    .map(|o| o.get::<Option<String>>("class"))
                    .transpose()?
                    .flatten();
                let classes = match class.as_deref() {
                    None | Some("read") => Classes::READ,
                    Some("read_index") => Classes::READ | Classes::READ_INDEX,
                    Some(other) => {
                        return Err(mlua::Error::runtime(format!(
                            "ned.GitRepo:run: no class `{other}`"
                        )));
                    }
                };
                let cancel = task_cancel(&lua)?;
                let read = this.0.run(Invocation::new(classes, argv), cancel.child());
                let out = cancellable(&cancel, read)
                    .await?
                    .map_err(sections::git_error)
                    .map_err(from_kinded)?;
                if out.truncated {
                    return Err(mlua::Error::runtime(
                        "ned.GitRepo:run: Git output exceeded the capture limit",
                    ));
                }
                let result = lua.create_table()?;
                result.set("code", out.code())?;
                result.set("stdout", lua.create_string(&out.stdout)?)?;
                result.set("stderr", lua.create_string(&out.stderr)?)?;
                Ok(result)
            },
        );
        methods.add_async_method(
            "write",
            |lua, this, (argv, opts): (Vec<String>, Option<Table>)| async move {
                let scope = opts
                    .map(|o| o.get::<Option<Vec<String>>>("scope"))
                    .transpose()?
                    .flatten();
                let classes = classes_of(scope.as_deref())?;
                let core = door(&lua)?;
                let op = WriteOp::raw(Invocation::new(classes, argv));
                let outcome = process_buffer::run(&core, &this.0, GitRun::Write(op))
                    .await
                    .map_err(from_kinded)?;
                Ok(outcome.write)
            },
        );
        methods.add_async_method("checkpoint", |lua, this, label: String| async move {
            let cancel = task_cancel(&lua)?;
            let checkpoints = this.0.checkpoints();
            let create = checkpoints.create(USER_SESSION, &label, cancel.child());
            let taken = cancellable(&cancel, create)
                .await?
                .map_err(sections::git_error)
                .map_err(from_kinded)?;
            Ok(taken.at.refname())
        });
    }
}

fn classes_of(scope: Option<&[String]>) -> mlua::Result<Classes> {
    let Some(names) = scope else {
        return Ok(Classes::INDEX | Classes::WORKTREE | Classes::REFS);
    };
    names.iter().try_fold(Classes::empty(), |classes, name| {
        let class = match name.as_str() {
            "index" => Classes::INDEX,
            "worktree" => Classes::WORKTREE,
            "refs" => Classes::REFS,
            "config" => Classes::CONFIG,
            "sequencer" => Classes::SEQUENCER,
            other => {
                return Err(mlua::Error::runtime(format!(
                    "ned.GitRepo:write: no scope `{other}`"
                )));
            }
        };
        Ok(classes | class)
    })
}

fn paths(diff: &DiffSet) -> Vec<String> {
    diff.files.iter().map(|f| f.path.to_string()).collect()
}

fn status(lua: &Lua, snapshot: &Arc<RepoSnapshot>) -> mlua::Result<Table> {
    let table = lua.create_table()?;
    table.set("generation", snapshot.generation.0)?;
    table.set("writes", snapshot.writes)?;
    table.set("branch", snapshot.branch())?;
    table.set("busy", snapshot.busy)?;
    let untracked: Vec<String> = snapshot.status.untracked().map(ToString::to_string).collect();
    table.set("untracked", untracked)?;
    table.set("unstaged", paths(&snapshot.unstaged))?;
    table.set("staged", paths(&snapshot.staged))?;
    table.set("stashes", snapshot.stashes.len())?;
    table.set("error", snapshot.error.as_ref().map(ToString::to_string))?;
    Ok(table)
}

fn door(lua: &Lua) -> mlua::Result<AsyncCx> {
    ned_lua::module::core(lua)
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    ned_lua::module::register(reg, GitModule)
}
