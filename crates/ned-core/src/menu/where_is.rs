// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Command help lists menu keys that run the command or open its menu. A feature that
//! creates menus on demand can describe them for help without opening one.

use std::rc::Rc;
use std::sync::Arc;

use ned_base::UnitId;
use rustc_hash::FxHashSet;

use super::engine::{names, spec};
use super::spec::{MenuSpec, SuffixAction};
use crate::cx::AsyncCx;
use crate::editor::Editor;
use crate::registry::Registrar;

pub type MenuLister = fn(&AsyncCx) -> Vec<MenuSpec>;

#[derive(Default)]
struct Listers(Vec<(UnitId, MenuLister)>);

pub fn define_lister(reg: &mut Registrar<'_>, lister: MenuLister) {
    let unit = reg.unit();
    reg.editor()
        .ext
        .get_or_default::<Listers>()
        .0
        .push((unit, lister));
    reg.record(move |cx| {
        if let Some(listers) = cx.editor().ext.get_mut::<Listers>() {
            listers.0.retain(|(owner, _)| *owner != unit);
        }
    });
}

/// Call outside reads and updates. Listers read the editor through `core`.
pub fn every(core: &AsyncCx) -> Vec<Rc<MenuSpec>> {
    let listers = core
        .read(|r| {
            r.editor()
                .ext
                .get::<Listers>()
                .map(|listers| listers.0.iter().map(|(_, lister)| *lister).collect::<Vec<_>>())
        })
        .ok()
        .flatten()
        .unwrap_or_default();
    let listed: Vec<MenuSpec> = listers.into_iter().flat_map(|lister| lister(core)).collect();
    core.read(|r| merged(r.editor(), listed)).unwrap_or_default()
}

fn merged(ed: &Editor, listed: Vec<MenuSpec>) -> Vec<Rc<MenuSpec>> {
    let mut menus: Vec<Rc<MenuSpec>> = names(ed).iter().filter_map(|name| spec(ed, name)).collect();
    let mut seen: FxHashSet<Arc<str>> = menus.iter().map(|menu| Arc::clone(&menu.name)).collect();
    for menu in listed {
        if seen.insert(Arc::clone(&menu.name)) {
            menus.push(Rc::new(menu));
        }
    }
    menus.sort_by(|a, b| a.name.cmp(&b.name));
    menus
}

/// Respect detail but ignore conditions. Keep the first spelling of each key.
pub fn keys_running(spec: &MenuSpec, name: &str) -> Vec<Arc<str>> {
    let mut keys: Vec<(Arc<str>, Option<ned_display::KeySeq>)> = Vec::new();
    for suffix in spec.groups.iter().flat_map(|group| &group.suffixes) {
        let runs = match &suffix.action {
            SuffixAction::Command(target) | SuffixAction::Menu(target) => &**target == name,
            SuffixAction::Call(_) => false,
        };
        if !runs || !MenuSpec::shows(suffix.detail, spec.detail) {
            continue;
        }
        let parsed = ned_display::parse_keys(&suffix.key).ok();
        let seen = keys.iter().any(|(spelling, keys)| match (keys, &parsed) {
            (Some(keys), Some(parsed)) => keys == parsed,
            _ => *spelling == suffix.key,
        });
        if !seen {
            keys.push((Arc::clone(&suffix.key), parsed));
        }
    }
    keys.into_iter().map(|(spelling, _)| spelling).collect()
}

pub fn places<'a>(menus: &'a [Rc<MenuSpec>], name: &str) -> Vec<(&'a Rc<MenuSpec>, Vec<Arc<str>>)> {
    menus
        .iter()
        .filter_map(|menu| {
            let keys = keys_running(menu, name);
            (!keys.is_empty()).then_some((menu, keys))
        })
        .collect()
}
