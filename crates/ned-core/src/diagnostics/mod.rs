// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Diagnostics are grouped by buffer and source. The UI, ned-api and IDE server share
//! one immutable snapshot per batch.
//! Drop results older than the change log because their ranges can no longer be mapped.

pub mod map;
pub mod store;

use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, FaceId, UnitId};

pub use self::store::{
    Counts, DiagSnapshot, DiagSource, DiagTags, Diagnostic, DiagnosticsStore, LspReport, Severity,
};
use crate::cx::AsyncCx;
use crate::editor::Editor;
use crate::registry::{RegisterError, Registrar};

crate::declare_options! {
    /// Whether ned checks buffers and shows their diagnostics: a language server's and the command
    /// checkers'. A Rust file without a server is checked by `cargo clippy`, which builds the project and
    /// so runs its code: outside `project.trusted_dirs`, that check runs when you save the file or use
    /// `lsp.diagnostics_check`, not when you open it.
    pub ENABLE: bool = "lsp.diagnostics", default false, scopes GLOBAL, flags PERSIST;
}

/// Severity faces add their underline to the highlight below them.
#[derive(Clone, Copy, Debug)]
pub struct Underlines(pub [FaceId; 3]);

/// Wait for server lookup and any trust prompt so the server can claim the buffer first.
#[derive(Clone, Copy)]
pub struct ServerLookup(pub fn(AsyncCx, BufferId) -> LocalBoxFuture<'static, ()>);

/// True when a command checker started or is waiting for project trust.
#[derive(Clone, Copy)]
pub struct RequestCheck(pub fn(&mut crate::Cx<'_>, BufferId) -> bool);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CheckerInput {
    /// Includes unsaved edits.
    Stdin,
    File,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CheckerDir {
    File,
    /// Falls back to the file's directory outside a project.
    Root,
}

#[derive(Clone, Debug, Hash)]
pub struct CheckerDef {
    pub name: Arc<str>,
    pub languages: Arc<[Arc<str>]>,
    pub program: Arc<str>,
    /// Its arguments; `{file}` stands for the buffer's file.
    pub args: Arc<[Arc<str>]>,
    pub input: CheckerInput,
    pub dir: CheckerDir,
    /// Nonzero exit codes that indicate reported problems. Other nonzero codes fail the check.
    /// `None` allows any exit code. In both cases a nonzero exit needs diagnostics.
    pub problem_exits: Option<Arc<[i32]>>,
    pub owner: UnitId,
}

impl CheckerDef {
    pub fn checks(&self, language: &str) -> bool {
        self.languages.iter().any(|l| &**l == language)
    }
}

#[derive(Default)]
struct Checkers {
    registered: Vec<CheckerDef>,
    active: Vec<CheckerDef>,
}

impl Checkers {
    fn refresh(&mut self) {
        self.active.clear();
        let mut seen = std::collections::HashSet::new();
        self.active.extend(
            self.registered
                .iter()
                .rev()
                .filter(|c| seen.insert(&c.name))
                .cloned(),
        );
    }
}

/// Try user definitions before built-ins. Restore the previous definition on rollback
/// only if this unit still owns the name.
pub fn define_checker(reg: &mut Registrar<'_>, mut def: CheckerDef) {
    def.owner = reg.unit();
    let unit = reg.unit();
    let list = reg.editor().ext.get_or_default::<Checkers>();
    list.registered.push(def);
    list.refresh();
    reg.record(move |cx| {
        let list = cx.editor().ext.get_or_default::<Checkers>();
        list.registered.retain(|c| c.owner != unit);
        list.refresh();
    });
}

pub fn checkers(ed: &Editor) -> &[CheckerDef] {
    ed.ext.get::<Checkers>().map_or(&[], |c| &c.active)
}

/// Scripts also use `DiagSource::Checker` for sets that no registered checker owns.
pub fn is_command_checker(ed: &Editor, src: &DiagSource) -> bool {
    matches!(src, DiagSource::Checker(name) if checkers(ed).iter().any(|c| c.name == *name))
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)
}
