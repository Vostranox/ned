// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Compilation and Git consult popup rules inside `update`, so rules cannot call Lua.
//! For top and bottom slots, `width` counts rows.

use std::sync::Arc;

use mlua::{Lua, Table};
use ned_core::buffer::Role;
use ned_core::cx::Cx;
use ned_core::keymap::places::Wanted;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::view::display_rule::{self, DisplayAction, DisplayParams, Fit, NamedMatch, RuleInfo};
use ned_core::view::float::FloatAnchor;
use ned_core::view::side::Side;

use super::modal::Registration;
use super::view::{View, buffer_of};
use super::{field, refuse_unknown};
use crate::error::invalid;
use crate::vm::Shared;
use crate::{convert, embed};

const RULE_FIELDS: [&str; 16] = [
    "mode",
    "kind",
    "role",
    "opt",
    "action",
    "fit",
    "rows",
    "fit_percent",
    "percent",
    "select",
    "no_other_window",
    "dedicated",
    "anchor",
    "side",
    "slot",
    "width",
];

const PARAM_FIELDS: [&str; 11] = [
    "fit",
    "rows",
    "fit_percent",
    "percent",
    "select",
    "no_other_window",
    "dedicated",
    "anchor",
    "side",
    "slot",
    "width",
];

struct RuleSpec {
    when: NamedMatch,
    action: DisplayAction,
    params: DisplayParams,
}

fn action_of(lua: &Lua, name: &str, t: Option<&Table>) -> mlua::Result<DisplayAction> {
    let anchor = field::<String>(t, "anchor")?;
    let anchor = anchor.as_deref();
    Ok(match name {
        "same" => DisplayAction::Same,
        "reuse" => DisplayAction::Reuse,
        "other" => DisplayAction::Other,
        "bottom_popup" => DisplayAction::BottomPopup,
        "below" => DisplayAction::Below,
        "right" => DisplayAction::Right,
        "tab" => DisplayAction::Tab,
        "none" => DisplayAction::None,
        "side" => side_action(lua, t)?,
        "float" => DisplayAction::Float(match anchor.unwrap_or("frame") {
            "cursor" => FloatAnchor::Cursor,
            "view" => FloatAnchor::View,
            "frame" => FloatAnchor::Frame,
            "top" => FloatAnchor::Top,
            "bottom" => FloatAnchor::Bottom,
            other => return Err(invalid(lua, format!("unknown float anchor `{other}`"))),
        }),
        other => return Err(invalid(lua, format!("unknown display action `{other}`"))),
    })
}

fn side_action(lua: &Lua, t: Option<&Table>) -> mlua::Result<DisplayAction> {
    let side = match field::<String>(t, "side")?.as_deref() {
        None => Side::Left,
        Some(name) => Side::named(name).ok_or_else(|| invalid(lua, format!("unknown side `{name}`")))?,
    };
    Ok(DisplayAction::Side {
        side,
        slot: field::<i32>(t, "slot")?.unwrap_or(0),
        size: field::<u16>(t, "width")?.map(Fit::MaxRows),
    })
}

fn action_name(action: DisplayAction) -> (&'static str, Option<&'static str>) {
    match action {
        DisplayAction::Same => ("same", None),
        DisplayAction::Reuse => ("reuse", None),
        DisplayAction::Other => ("other", None),
        DisplayAction::BottomPopup => ("bottom_popup", None),
        DisplayAction::Below => ("below", None),
        DisplayAction::Right => ("right", None),
        DisplayAction::Tab => ("tab", None),
        DisplayAction::None => ("none", None),
        DisplayAction::Side { .. } => ("side", None),
        DisplayAction::Float(anchor) => (
            "float",
            Some(match anchor {
                FloatAnchor::Cursor => "cursor",
                // A float beside another is the completion popup's documentation, never a rule's.
                FloatAnchor::View | FloatAnchor::Beside | FloatAnchor::Below => "view",
                FloatAnchor::Frame => "frame",
                FloatAnchor::Top => "top",
                FloatAnchor::Bottom => "bottom",
            }),
        ),
    }
}

fn params_of(lua: &Lua, t: &Table, defaults: DisplayParams) -> mlua::Result<DisplayParams> {
    let heights = [
        t.get::<Option<u16>>("fit")?
            .map(|max_rows| Fit::ContentRows { max_rows }),
        t.get::<Option<u16>>("rows")?.map(Fit::MaxRows),
        t.get::<Option<u8>>("fit_percent")?
            .map(|max_percent| Fit::Content { max_percent }),
        t.get::<Option<u8>>("percent")?.map(Fit::Max),
    ];
    let mut given = heights.into_iter().flatten();
    let height = given.next().unwrap_or(defaults.height);
    if given.next().is_some() {
        return Err(invalid(
            lua,
            "a display takes one of fit, rows, fit_percent and percent",
        ));
    }
    Ok(DisplayParams {
        height,
        select: t.get::<Option<bool>>("select")?.unwrap_or(defaults.select),
        no_other_window: t
            .get::<Option<bool>>("no_other_window")?
            .unwrap_or(defaults.no_other_window),
        dedicated: t.get::<Option<bool>>("dedicated")?.unwrap_or(defaults.dedicated),
    })
}

fn rule_of(lua: &Lua, t: &Table) -> mlua::Result<RuleSpec> {
    refuse_unknown(lua, t, &RULE_FIELDS, "ned.popup.match")?;
    let mut matchers = Vec::new();
    if let Some(mode) = t.get::<Option<String>>("mode")? {
        matchers.push(NamedMatch::Mode(Arc::from(mode)));
    }
    if let Some(kind) = t.get::<Option<String>>("kind")? {
        matchers.push(NamedMatch::Kind(Arc::from(kind)));
    }
    if let Some(role) = t.get::<Option<String>>("role")? {
        let role = Role::named(&role).ok_or_else(|| invalid(lua, format!("unknown buffer role `{role}`")))?;
        matchers.push(NamedMatch::Role(role));
    }
    if let Some(opt) = t.get::<Option<Table>>("opt")? {
        let name: String = opt.get(1)?;
        let value = convert::from_lua(&Shared::of(lua)?, opt.get::<mlua::Value>(2)?)?;
        matchers.push(NamedMatch::Opt(Arc::from(name), value));
    }
    if matchers.len() != 1 {
        return Err(invalid(
            lua,
            "a rule matches by exactly one of kind, role, mode and opt",
        ));
    }
    let action = match t.get::<Option<String>>("action")? {
        Some(name) => action_of(lua, &name, Some(t))?,
        None => DisplayAction::BottomPopup,
    };
    // Only a bottom popup defaults to fitting the buffer, selecting it and skipping it in `window.other`.
    let defaults = if action == DisplayAction::BottomPopup {
        DisplayParams::POPUP
    } else {
        DisplayParams::PLAIN
    };
    Ok(RuleSpec {
        when: matchers.remove(0),
        action,
        params: params_of(lua, t, defaults)?,
    })
}

fn add(lua: &Lua, t: Table) -> mlua::Result<Registration> {
    let rule = rule_of(lua, &t)?;
    if let NamedMatch::Mode(mode) = &rule.when {
        crate::module::mention(lua, Wanted::Mode, &[mode])?;
    }
    let id = super::update(lua, |cx, shared| {
        let (unit, class) = shared.units.owner(cx.editor());
        let mut reg = Registrar::new(cx.editor(), unit, class);
        display_rule::add_named_rule(&mut reg, rule.when, rule.action, rule.params)
    })?;
    Ok(Registration::new(move |cx: &mut Cx<'_>| {
        display_rule::remove_rule(cx.editor(), id);
    }))
}

fn rule_table(lua: &Lua, rule: RuleInfo) -> mlua::Result<Table> {
    let t = lua.create_table()?;
    match rule.when {
        NamedMatch::Mode(mode) => t.set("mode", &*mode)?,
        NamedMatch::Kind(kind) => t.set("kind", &*kind)?,
        NamedMatch::Role(role) => t.set("role", role.name())?,
        NamedMatch::Opt(name, value) => {
            let opt = lua.create_table()?;
            opt.push(&*name)?;
            let shared = Shared::of(lua)?;
            opt.push(convert::to_lua(lua, &shared, &value)?)?;
            t.set("opt", opt)?;
        }
    }
    let (action, anchor) = action_name(rule.action);
    t.set("action", action)?;
    t.set("anchor", anchor)?;
    if let DisplayAction::Side { side, slot, size } = rule.action {
        t.set("side", side.name())?;
        t.set("slot", slot)?;
        if let Some(Fit::MaxRows(width)) = size {
            t.set("width", width)?;
        }
    }
    match rule.params.height {
        Fit::ContentRows { max_rows } => t.set("fit", max_rows)?,
        Fit::MaxRows(rows) => t.set("rows", rows)?,
        Fit::Content { max_percent } => t.set("fit_percent", max_percent)?,
        Fit::Max(percent) => t.set("percent", percent)?,
        // No height of its own: `popup.max_rows` caps it.
        Fit::Popup => {}
    }
    t.set("select", rule.params.select)?;
    t.set("no_other_window", rule.params.no_other_window)?;
    t.set("dedicated", rule.params.dedicated)?;
    Ok(t)
}

fn rules(lua: &Lua, (): ()) -> mlua::Result<Vec<Table>> {
    let core = super::core(lua)?;
    let rules = core
        .read(|r| display_rule::rules(r.editor()))
        .map_err(|err| super::reentrant(lua, err))?;
    rules.into_iter().map(|rule| rule_table(lua, rule)).collect()
}

/// The first matching rule wins. The supplied action and parameters are fallbacks.
fn display(
    lua: &Lua,
    (buf, action, params): (mlua::Value, Option<String>, Option<Table>),
) -> mlua::Result<Option<View>> {
    let buffer = buffer_of(lua, &buf)?.ok_or_else(|| invalid(lua, "display_buffer takes a buffer"))?;
    let action = action_of(lua, action.as_deref().unwrap_or("other"), params.as_ref())?;
    let params = match &params {
        Some(p) => {
            refuse_unknown(lua, p, &PARAM_FIELDS, "ned.display_buffer")?;
            params_of(lua, p, DisplayParams::PLAIN)?
        }
        None => DisplayParams::PLAIN,
    };
    let shown = super::update(lua, |cx, _| {
        display_rule::display_buffer(cx, buffer, action, params)
    })?;
    Ok(shown.map(View::new))
}

fn builtin_rules(lua: &Lua) -> mlua::Result<Vec<RuleSpec>> {
    let list: Table = embed::load(lua, "ned/popups.lua", "@ned/popups.lua")
        .ok_or_else(|| mlua::Error::runtime("ned/popups.lua is not embedded"))??
        .call(())?;
    list.sequence_values::<Table>()
        .map(|t| rule_of(lua, &t?))
        .collect()
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let mut builtin = Vec::new();
    super::install_with(reg, "popup", |vm| {
        let lua = vm.lua();
        let ns = vm.namespace("popup")?;
        ns.set("match", lua.create_function(add)?)?;
        ns.set("rules", lua.create_function(rules)?)?;
        ns.set(
            "toggle",
            lua.create_function(|lua, ()| {
                super::update(lua, |cx, _| display_rule::toggle_popup(cx).map(View::new))
            })?,
        )?;
        ns.set(
            "select",
            lua.create_function(|lua, ()| {
                super::update(lua, |cx, _| display_rule::select_popup(cx).map(View::new))
            })?,
        )?;
        vm.set("display_buffer", lua.create_function(display)?)?;
        builtin = builtin_rules(lua)?;
        Ok(())
    })?;
    // Within a class the newest rule is consulted first: the file's first rule goes in last.
    for rule in builtin.into_iter().rev() {
        display_rule::add_named_rule(reg, rule.when, rule.action, rule.params);
    }
    Ok(())
}

pub(crate) const STUBS: &str = r#"
fn ned.display_buffer(buf: ned.Buffer, action?: string, params?: {side?: "left"|"right"|"bottom"|"top", width?: integer, slot?: integer, select?: boolean, no_other_window?: boolean, dedicated?: boolean, fit?: integer, rows?: integer, fit_percent?: integer, percent?: integer, anchor?: string}): ned.View|nil -- Shows a buffer as the popup rules say, else by `action` (`"side"`: a side window).
fn ned.popup.match(rule: {kind?: string, role?: "file"|"scratch"|"tool"|"internal", mode?: string, opt?: table, action?: string, side?: "left"|"right"|"bottom"|"top", slot?: integer, width?: integer, fit?: integer, rows?: integer, fit_percent?: integer, percent?: integer, anchor?: string, no_other_window?: boolean, dedicated?: boolean, select?: boolean}): ned.Handle -- Adds a declarative popup rule.
fn ned.popup.rules(): table[] -- The rules, first match first.
fn ned.popup.toggle(): ned.View|nil -- Hides the popup, or shows the last one again.
fn ned.popup.select(): ned.View|nil -- Selects the popup.
"#;
