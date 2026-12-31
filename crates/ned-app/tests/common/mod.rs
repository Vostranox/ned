// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(dead_code, reason = "each test target uses the helpers it needs")]
#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]
#![allow(
    clippy::disallowed_methods,
    reason = "the test thread prepares files and waits for the editor"
)]

use std::time::Duration;

use futures_util::future::LocalBoxFuture;
use ned_app::headless::{Harness, HarnessOpts};
use ned_base::{BufferId, ViewId};
use ned_core::Editor;
use ned_core::command::{CmdFlags, CmdResult, CommandDef, Handler, Invocation, cancellable};
use ned_core::cx::{AsyncCx, Cx};
use ned_core::keymap::describe::KeyNames;
use ned_core::keymap::{Binding, repeat};
use ned_core::registry::{OwnerClass, Registrar};
use ned_core::value::{ScriptError, Value};
use ned_lua::Vm;
use ned_lua::unit::{self, UnitOptions};

pub fn harness() -> Harness {
    Harness::new(HarnessOpts::default()).expect("the harness starts")
}

pub(super) fn key_for(h: &Harness, commands: &[&str]) -> String {
    h.core()
        .read(|r| {
            let mut keys = KeyNames::focused(r, h.core());
            commands.iter().find_map(|name| keys.bound_key(name))
        })
        .expect("free")
        .unwrap_or_else(|| panic!("no active key for {commands:?}"))
}

pub fn add_user_scheme(h: &mut Harness, path: &str, source: &str) {
    let (path, text) = (path.to_owned(), std::sync::Arc::<str>::from(source));
    h.update(move |cx| {
        let schemes = cx.editor().ext.get_or_default::<ned_lua::unit::UserSchemes>();
        schemes.enable(true);
        schemes.insert(path, text);
    });
}

pub(super) const KEY_INIT_EXAMPLES: [(&str, &str); 3] = [
    ("keys", include_str!("../../../../examples/keys/keys.lua")),
    ("modal", include_str!("../../../../examples/keys/modal.lua")),
    ("moving", include_str!("../../../../examples/keys/moving.lua")),
];

pub(super) const KEY_SCHEME: (&str, &str) = (
    "my-scheme",
    include_str!("../../../../examples/keys/my-scheme.lua"),
);

pub(super) fn shipped_schemes() -> Vec<String> {
    let mut names: Vec<String> = ned_lua::embed::files()
        .filter_map(|(path, _)| unit::scheme_of(path.strip_prefix(unit::SHIPPED_SCHEMES_DIR)?))
        .map(str::to_owned)
        .collect();
    names.sort_unstable();
    names.dedup();
    names
}

pub(super) fn run_scheme(h: &mut Harness, name: &str) -> Option<unit::UnitReport> {
    let (unit_name, source) = (unit::scheme_unit(name), unit::scheme_source(name));
    let opts = UnitOptions {
        startup: false,
        class: OwnerClass::Scheme,
        ..UnitOptions::startup()
    };
    h.run("scheme", move |core| async move {
        unit::run_source(&core, &unit_name, source.as_bytes(), &opts)
    })
}

pub(super) fn eval_lua(h: &mut Harness, name: &'static str, source: String) -> Result<Value, ScriptError> {
    h.run(name, move |core| async move {
        let vm = Vm::of(&core).expect("the editor has a VM");
        vm.eval(&core, name, &source)
    })
    .expect("the evaluation ran")
}

pub fn harness_with(files: &[(&str, &str)]) -> Harness {
    Harness::new(HarnessOpts {
        files: files
            .iter()
            .map(|(p, c)| ((*p).to_owned(), (*c).to_owned()))
            .collect(),
        ..HarnessOpts::default()
    })
    .expect("the harness starts")
}

pub fn define(h: &mut Harness, name: &str, handler: Handler, flags: CmdFlags, key: &str) {
    let (name, key) = (name.to_owned(), key.to_owned());
    h.update(move |cx| {
        let ed = cx.editor();
        let unit = ed.units.open("test");
        let mut reg = Registrar::new(ed, unit, OwnerClass::User);
        let def = CommandDef::anywhere(&name, "A test command.", handler).with_flags(flags);
        reg.command(def).expect("the test command registers");
        reg.bind("global", &key, Binding::command(&name))
            .expect("the test key binds");
    });
}

pub fn insert_at_head(cx: &mut Cx<'_>, view: ViewId, text: &str) -> CmdResult {
    let ed = cx.editor();
    let Some(buffer) = ed.views.get(view).map(|v| v.buffer) else {
        return Ok(());
    };
    ed.flush(buffer);
    let head = ed.views[view].sels.primary().head;
    cx.edit(buffer)
        .map_err(|e| ned_core::command::CmdError::user(e.to_string()))?
        .insert(head, text)
        .map_err(|e| ned_core::command::CmdError::user(e.to_string()))?;
    let ed = cx.editor();
    ed.flush(buffer);
    let mut sel = *ed.views[view].sels.primary();
    sel.head = head + text.len();
    let primary = ed.views[view].sels.primary_index();
    ed.views[view].sels.set(primary, sel);
    Ok(())
}

pub fn sleep_then_insert(
    core: AsyncCx,
    inv: Invocation,
    ms: u64,
    text: &'static str,
) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let due = core.services().clock.now() + Duration::from_millis(ms);
        // Quit cancels this sleep only while the command is in the foreground.
        cancellable(&inv.cancel, core.sleep_until(due)).await?;
        core.update(|cx| insert_at_head(cx, inv.view, text))?
    })
}

pub fn buffer_id(h: &Harness, name: &str) -> BufferId {
    h.core()
        .read(|r| r.editor().buffers.by_name(name))
        .expect("the editor is free")
        .expect("the buffer exists")
}

pub fn tainted(h: &Harness) -> bool {
    h.core()
        .read(|r| r.editor().is_tainted())
        .expect("the editor is free")
}

pub fn last_command(h: &Harness) -> Option<String> {
    h.core()
        .read(|r| {
            let ed = r.editor();
            let id = ed.cmdloop.outside.last_command?;
            ed.reg.commands.get(id).map(|d| d.name.to_string())
        })
        .expect("the editor is free")
}

/// Each slot bound by this class, skipping the intermediate prefixes of multi-key bindings.
pub fn slots_of(ed: &Editor, class: OwnerClass) -> Vec<(String, String, Binding)> {
    let mut slots = Vec::new();
    for (_, km) in ed.reg.keymaps.iter() {
        let mut add = |at: String, slot: &ned_core::keymap::map::Slot| {
            if let Some((binding, _)) = slot.get(class)
                && !matches!(binding, Binding::Prefix(p) if is_internal_prefix(ed, *p))
            {
                slots.push((km.name.to_string(), at, binding.clone()));
            }
        };
        for (key, slot) in km.bindings() {
            add(key.to_string(), slot);
        }
        for (command, slot) in km.remaps() {
            let name = ed.reg.commands.get(*command).map_or("?", |d| &d.name);
            add(format!("<remap> <{name}>"), slot);
        }
        add("[t]".to_owned(), km.default_slot());
        add("[printable]".to_owned(), km.printable_slot());
    }
    slots
}

fn is_internal_prefix(ed: &Editor, map: ned_base::KeymapId) -> bool {
    ed.reg.keymaps.get(map).is_none_or(|km| km.implicit_prefix)
}

pub fn commands_of(binding: &Binding) -> Vec<String> {
    match binding {
        Binding::Command(call) => {
            let target = call
                .args
                .as_deref()
                .and_then(<[Value]>::first)
                .and_then(|spec| match spec {
                    Value::Map(spec) if &*call.name == "prompt.pivot" => {
                        spec.get("cmd")?.as_str().map(str::to_owned)
                    }
                    _ => None,
                });
            std::iter::once(call.name.to_string()).chain(target).collect()
        }
        Binding::When(inner, _) => commands_of(inner),
        Binding::Prefix(_) | Binding::Hide | Binding::Undefined => Vec::new(),
    }
}

/// An owned placeholder counts as a command.
pub fn is_command(ed: &Editor, name: &str) -> bool {
    ed.reg
        .commands
        .id(name)
        .and_then(|id| ed.reg.commands.get(id))
        .is_some_and(|d| !d.flags.contains(CmdFlags::PLACEHOLDER) || d.owner != Default::default())
}

pub fn unknown_bindings(ed: &Editor, class: OwnerClass) -> Vec<String> {
    let mut unknown = Vec::new();
    let mut check = |map: &str, keys: &str, binding: &Binding| {
        for name in commands_of(binding) {
            if !is_command(ed, &name) {
                unknown.push(format!("{map} {keys}: {name}"));
            }
        }
    };
    for (map, keys, binding) in slots_of(ed, class) {
        check(&map, &keys, &binding);
    }
    for group in repeat::groups(ed).into_iter().filter(|g| g.class == class) {
        for (key, binding) in &group.def.rows {
            check("repeat", &key.to_string(), binding);
        }
    }
    unknown
}
