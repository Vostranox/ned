// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_core::AsyncCx;
use ned_core::command::{
    ArgSpec, ArgValue, Args, CmdError, CmdResult, CommandDef, Handler, Invocation, SourceSpec,
};
use ned_core::option::OptType;
use ned_core::option::scope::OptScope;
use ned_core::option::store;
use ned_core::prompt::{Asker, ask_with_default};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::value::Value;
use ned_core::view::frame::{FONT_FAMILY, FONT_PROSE_FAMILY};

use crate::settings;

pub const SELECT: &str = "font.select";

pub(crate) fn is_family_option(name: &str, ty: &OptType) -> bool {
    matches!(ty, OptType::FontFamily) || name == FONT_FAMILY.name || name == FONT_PROSE_FAMILY.name
}

/// The named picker starts listing families after the prompt opens.
pub(crate) fn family_source(name: &str) -> SourceSpec {
    SourceSpec::Named(Arc::from(if name == FONT_PROSE_FAMILY.name {
        "prose-font-families"
    } else {
        "font-families"
    }))
}

/// Match the installed-font picker's case-insensitive family names.
fn same_family(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

async fn choose(core: &AsyncCx, family: &str) -> CmdResult {
    let id = core
        .read(|r| r.editor().reg.options.id(FONT_FAMILY.name))?
        .ok_or_else(|| CmdError::user("No option font.family"))?;
    settings::set(core, id, Value::from(family)).await?;
    core.update(|cx| settings::show_change(cx.editor(), id, FONT_FAMILY.name, family))?;
    Ok(())
}

fn select(core: AsyncCx, inv: Invocation, args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        if let Some(ArgValue::Text(name) | ArgValue::Value(Value::Str(name))) = args.get(0) {
            return choose(&core, name).await;
        }
        let current = core.read(|r| {
            let ed = r.editor();
            ed.reg
                .options
                .id(FONT_FAMILY.name)
                .map(|id| store::effective(ed, id, &OptScope::Global))
        })?;
        let current = match current {
            Some(Value::Str(name)) => name,
            _ => Arc::default(),
        };
        let spec = ArgSpec::Choose {
            prompt: Arc::from("Font: "),
            source: family_source(FONT_FAMILY.name),
        };
        match ask_with_default(&core, Asker::of(&inv), &spec, &current).await? {
            ArgValue::Text(name) if !name.is_empty() && !same_family(&name, &current) => {
                choose(&core, &name).await
            }
            _ => Ok(()),
        }
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.command(CommandDef::anywhere(
        SELECT,
        "Choose the font family of every window among the installed ones: the family in use first, then \
         the fixed-pitch families, then the others. `\\[settings.save]` saves it; in the picker \
         `\\<prompt>\\[prompt.submit]` sets `font.family` for this session and `\\[prompt.abort]` keeps the \
         family you had.",
        Handler::Async(select),
    ))?;
    Ok(())
}
