// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::fmt;
use std::ops::Range;
use std::vec;

use ned_base::Pos;
use slotmap::SlotMap;

use super::{IKey, Slot};

pub struct Overlapping<'a, T> {
    slots: &'a SlotMap<IKey, Slot<T>>,
    found: vec::IntoIter<(IKey, Range<Pos>)>,
}

impl<'a, T> Overlapping<'a, T> {
    pub(super) fn new(slots: &'a SlotMap<IKey, Slot<T>>, found: Vec<(IKey, Range<Pos>)>) -> Self {
        Self {
            slots,
            found: found.into_iter(),
        }
    }
}

impl<'a, T> Iterator for Overlapping<'a, T> {
    type Item = (IKey, Range<Pos>, &'a T);

    fn next(&mut self) -> Option<Self::Item> {
        let slots = self.slots;
        self.found
            .find_map(|(key, range)| slots.get(key).map(|slot| (key, range, &slot.value)))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (0, Some(self.found.len()))
    }
}

impl<T> fmt::Debug for Overlapping<'_, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Overlapping")
            .field("remaining", &self.found.len())
            .finish_non_exhaustive()
    }
}
