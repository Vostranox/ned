// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! User rules precede mode rules within a detection step.
//! For globs, case-sensitive matches and then specificity take priority over rule order.
//! The mode may be defined later.

use std::sync::Arc;

use mlua::{Lua, Table, UserData, UserDataMethods};
use ned_base::ErrorKind;
use ned_core::keymap::places::Wanted;
use ned_core::mode::detect::{self, FileRule, Matcher, RuleId};
use ned_core::registry::{RegisterError, Registrar};

use super::refuse_unknown;
use crate::error;

const FIELDS: [&str; 5] = ["ext", "glob", "interpreter", "first_line", "mode"];

struct RuleHandle(RuleId);

impl UserData for RuleHandle {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("remove", |lua, this, ()| {
            let id = this.0;
            super::update(lua, |cx, _| detect::remove_rule(cx.editor(), id))
        });
    }
}

fn add(lua: &Lua, spec: Table) -> mlua::Result<RuleHandle> {
    refuse_unknown(lua, &spec, &FIELDS, "ned.filetype.add")?;
    let mode: String = spec
        .get::<Option<String>>("mode")?
        .ok_or_else(|| error::raise(lua, ErrorKind::InvalidArgument, "a file type rule needs a `mode`"))?;
    let matchers = [
        spec.get::<Option<String>>("ext")?
            .map(|ext| Matcher::Glob(Arc::from(format!("*.{}", ext.trim_start_matches('.'))))),
        spec.get::<Option<String>>("glob")?
            .map(|g| Matcher::Glob(Arc::from(g))),
        spec.get::<Option<String>>("interpreter")?
            .map(|i| Matcher::Interpreter(Arc::from(i))),
        spec.get::<Option<String>>("first_line")?
            .map(|p| Matcher::FirstLine(Arc::from(p))),
    ];
    let mut given = matchers.into_iter().flatten();
    let (Some(matcher), None) = (given.next(), given.next()) else {
        return Err(error::raise(
            lua,
            ErrorKind::InvalidArgument,
            "a file type rule needs exactly one of `ext`, `glob`, `interpreter` and `first_line`",
        ));
    };
    crate::module::mention(lua, Wanted::Mode, &[&mode])?;
    let rule = FileRule {
        matcher,
        mode: Arc::from(mode),
    };
    crate::module::registrar(lua, |reg| detect::add_rule(reg, rule))?
        .map(RuleHandle)
        .map_err(|err| super::refused(lua, err))
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    super::install_with(reg, "filetype", |vm| {
        let filetype: Table = vm.namespace("filetype")?;
        filetype.set("add", vm.lua().create_function(add)?)
    })
}

pub(crate) const STUBS: &str = r#"
fn ned.filetype.add(rule: {ext?: string, glob?: string, interpreter?: string, first_line?: string, mode: string}): ned.Handle -- An extra detection rule (`interpreter` is a pattern of the `#!` interpreter's whole name).
"#;
