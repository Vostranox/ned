// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::cell::RefCell;

use mlua::{Lua, MultiValue, UserData, UserDataMethods};
use ned_core::files::save as file_save;

/// Group saves until the handle closes so the project checker runs once.
pub(crate) struct SaveBatch(RefCell<Option<file_save::SaveBatch>>);

impl SaveBatch {
    fn close(&self) {
        drop(self.0.borrow_mut().take());
    }
}

impl UserData for SaveBatch {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("close", |_, this, ()| {
            this.close();
            Ok(())
        });
        methods.add_meta_method("__close", |_, this, _: MultiValue| {
            this.close();
            Ok(())
        });
    }
}

pub(crate) fn open(lua: &Lua, (): ()) -> mlua::Result<SaveBatch> {
    let core = super::core(lua)?;
    core.update(|cx| file_save::save_batch(cx.editor()))
        .map(|batch| SaveBatch(RefCell::new(Some(batch))))
        .map_err(|err| super::reentrant(lua, err))
}
