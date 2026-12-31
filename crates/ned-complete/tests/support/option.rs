// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use ned_app::headless::Harness;
use ned_core::value::Value;

pub(crate) fn set_option(h: &mut Harness, name: &'static str, value: Value) {
    h.run("test.option", move |core| async move {
        let id = core
            .read(|r| r.editor().reg.options.id(name))
            .expect("free")
            .expect("the option exists");
        core.set_option(id, ned_core::option::OptScope::Global, value)
            .await
            .expect("set");
    })
    .expect("set at once");
}
