// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Load units group registrations for rollback on failure, reload or re-evaluation.

use std::collections::HashMap;
use std::sync::Arc;

use ned_base::UnitId;
use slotmap::SlotMap;

use crate::cx::Cx;
use crate::registry::{RegisterError, Registrar};

/// Units can unload in any order. Leave a newer unit's command or binding in place.
pub type Inverse = Box<dyn FnOnce(&mut Cx<'_>)>;

/// A reload can reuse a package name for a different source or entry point.
#[derive(Debug, PartialEq, Eq)]
pub struct PackageId {
    pub name: String,
    pub locator: String,
    pub main: Option<String>,
}

#[derive(Default)]
pub struct PackageUnits(pub HashMap<UnitId, Arc<PackageId>>);

pub struct Unit {
    pub name: Arc<str>,
    /// A registration group that rolls back separately from its named source.
    pub part: bool,
    /// The inverses of its registrations, oldest first.
    pub inverses: Vec<Inverse>,
}

impl std::fmt::Debug for Unit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Unit")
            .field("name", &self.name)
            .field("inverses", &self.inverses.len())
            .finish()
    }
}

#[derive(Debug, Default)]
pub struct UnitLedger {
    units: SlotMap<UnitId, Unit>,
}

impl UnitLedger {
    pub fn open(&mut self, name: &str) -> UnitId {
        self.units.insert(Unit {
            name: Arc::from(name),
            part: false,
            inverses: Vec::new(),
        })
    }

    /// Record part of a source under its own rollback id, without a separate entry in Help.
    pub fn open_part(&mut self, source: Arc<str>) -> UnitId {
        self.units.insert(Unit {
            name: source,
            part: true,
            inverses: Vec::new(),
        })
    }

    pub fn move_part(&mut self, id: UnitId, source: Arc<str>) -> Option<Arc<str>> {
        let part = self.units.get_mut(id).filter(|u| u.part)?;
        Some(std::mem::replace(&mut part.name, source))
    }

    pub fn record(&mut self, unit: UnitId, inverse: Inverse) {
        if let Some(u) = self.units.get_mut(unit) {
            u.inverses.push(inverse);
        }
    }

    pub fn get(&self, id: UnitId) -> Option<&Unit> {
        self.units.get(id)
    }

    pub fn is_open(&self, id: UnitId) -> bool {
        self.units.contains_key(id)
    }

    pub fn registrations(&self, id: UnitId) -> usize {
        self.units.get(id).map_or(0, |u| u.inverses.len())
    }

    /// The names of open sources, excluding their separately owned parts.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.units.values().filter(|u| !u.part).map(|u| &*u.name)
    }

    pub fn iter(&self) -> impl Iterator<Item = (UnitId, &Unit)> {
        self.units.iter()
    }

    pub fn len(&self) -> usize {
        self.units.len()
    }

    pub fn is_empty(&self) -> bool {
        self.units.is_empty()
    }

    /// Removes `unit` and returns its inverses, newest first, for the caller to run (rollback).
    pub fn take_inverses(&mut self, unit: UnitId) -> Vec<Inverse> {
        let mut inverses = self.units.remove(unit).map(|u| u.inverses).unwrap_or_default();
        inverses.reverse();
        inverses
    }
}

/// Counts even inverses that leave a later registration in place.
pub fn rollback(cx: &mut Cx<'_>, unit: UnitId) -> usize {
    let inverses = cx.editor().units.take_inverses(unit);
    let undone = inverses.len();
    for inverse in inverses {
        inverse(cx);
    }
    undone
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}
