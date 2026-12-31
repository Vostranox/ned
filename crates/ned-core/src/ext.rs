// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::any::{Any, TypeId};
use std::fmt;

use rustc_hash::FxHashMap;

use crate::registry::{RegisterError, Registrar};

#[derive(Default)]
pub struct Extensions {
    /// `TypeId` is already hashed. Several slots are read on every keystroke.
    slots: FxHashMap<TypeId, Box<dyn Any>>,
}

impl fmt::Debug for Extensions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Extensions")
            .field("len", &self.slots.len())
            .finish()
    }
}

impl Extensions {
    pub fn get<T: 'static>(&self) -> Option<&T> {
        self.slots.get(&TypeId::of::<T>()).and_then(|v| v.downcast_ref())
    }

    pub fn get_mut<T: 'static>(&mut self) -> Option<&mut T> {
        self.slots
            .get_mut(&TypeId::of::<T>())
            .and_then(|v| v.downcast_mut())
    }

    pub fn insert<T: 'static>(&mut self, v: T) -> Option<T> {
        self.slots
            .insert(TypeId::of::<T>(), Box::new(v))
            .and_then(|old| old.downcast().ok().map(|old| *old))
    }

    pub fn get_or_default<T: Default + 'static>(&mut self) -> &mut T {
        let slot = self
            .slots
            .entry(TypeId::of::<T>())
            .or_insert_with(|| Box::new(T::default()));
        #[expect(
            clippy::expect_used,
            reason = "slots are keyed by their value's type, so the slot of `T` always holds a `T`"
        )]
        slot.downcast_mut()
            .expect("the slot of a type holds a value of that type")
    }

    pub fn remove<T: 'static>(&mut self) -> Option<T> {
        self.slots
            .remove(&TypeId::of::<T>())
            .and_then(|old| old.downcast().ok().map(|old| *old))
    }
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}
