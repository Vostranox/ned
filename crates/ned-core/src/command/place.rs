// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::sync::Arc;

/// Multiple names are alternatives.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum CommandPlace<N = Arc<[String]>> {
    #[default]
    Anywhere,
    /// The buffer's major mode (including its parents) or an enabled minor mode.
    Modes(N),
    /// A modal state, an active place, a key predicate or a situation such as `find-files`.
    States(N),
    Internal,
}

pub type StaticPlace = CommandPlace<&'static [&'static str]>;

impl From<StaticPlace> for CommandPlace {
    fn from(place: StaticPlace) -> Self {
        let names = |ns: &[&str]| ns.iter().map(|n| (*n).to_owned()).collect();
        match place {
            StaticPlace::Anywhere => Self::Anywhere,
            StaticPlace::Modes(ns) => Self::Modes(names(ns)),
            StaticPlace::States(ns) => Self::States(names(ns)),
            StaticPlace::Internal => Self::Internal,
        }
    }
}

impl CommandPlace {
    pub fn document(&self, doc: &str) -> Arc<str> {
        match self {
            Self::Anywhere => Arc::from(doc),
            Self::Internal => Arc::from(format!("Internal: {doc}")),
            Self::Modes(names) => Arc::from(format!("In {} mode: {doc}", names.join(" or "))),
            Self::States(names) => Arc::from(format!(
                "During {}: {doc}",
                names
                    .iter()
                    .map(|n| state_description(n))
                    .collect::<Vec<_>>()
                    .join(" or ")
            )),
        }
    }

    pub fn description(&self) -> Option<String> {
        match self {
            Self::Anywhere => None,
            Self::Modes(names) => Some(format!("works in: {}", names.join(", "))),
            Self::States(names) => {
                let names: Vec<_> = names.iter().map(|n| state_description(n)).collect();
                Some(format!("during: {}", names.join(", ")))
            }
            Self::Internal => Some("internal".into()),
        }
    }
}

fn state_description(name: &str) -> &str {
    match name {
        "search" => "a search",
        "picker" => "a picker",
        "prompt" => "a prompt",
        "menu" => "a menu",
        name => name,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CommandQuery {
    All,
    Here,
    InMap {
        map: ned_base::KeymapId,
        /// States supplied by the prompter for its selected target.
        states: Arc<[&'static str]>,
    },
}

/// The invocation site, captured before a new prompt takes over its interaction state.
#[derive(Clone, Debug, Default)]
pub struct CommandContext {
    pub view: ned_base::ViewId,
    pub show_all: bool,
    modes: rustc_hash::FxHashSet<Arc<str>>,
    states: rustc_hash::FxHashSet<Arc<str>>,
}

impl CommandContext {
    pub(crate) fn capture(
        r: &crate::ReadCx<'_>,
        core: &crate::AsyncCx,
        view: ned_base::ViewId,
        query: &CommandQuery,
    ) -> Self {
        use crate::keymap::{map, resolve};
        let ed = r.editor();
        let mut here = Self {
            view,
            ..Self::default()
        };
        let Some(v) = ed.views.get(view) else { return here };
        let Some(b) = ed.buffers.get(v.buffer) else {
            return here;
        };
        let buffer = v.buffer;
        let major = b.major;
        let modes = &ed.reg.modes;
        let active = crate::mode::activate::active_minors(ed, buffer);
        for id in crate::mode::def::derivation(modes, major).chain(active) {
            if let Some(name) = modes.name_of(id) {
                here.modes.insert(Arc::clone(name));
            }
        }
        if let Some(name) = ed.reg.states.name_of(b.modal.state) {
            here.states.insert(Arc::clone(name));
        }
        if crate::view::pointer::button_in(b, view, v.sels.primary().head).is_some() {
            here.add_state(crate::view::pointer::BUTTON);
        }
        let Some(resolver) = resolve::Resolver::for_view(ed, view, Some((r, core))) else {
            return here;
        };
        let extra = match query {
            CommandQuery::InMap { map, states } => {
                for state in states.iter() {
                    here.add_state(state);
                }
                Some(*map)
            }
            _ => None,
        };
        for map in resolver.layers().iter().map(|layer| layer.keymap).chain(extra) {
            for id in std::iter::once(map).chain(map::ancestors(ed, map)) {
                if let Some(name) = ed.reg.keymaps.name_of(id)
                    && ed.reg.keymaps.get(id).is_some_and(|m| m.retired.is_none())
                {
                    here.states.insert(Arc::clone(name));
                }
            }
        }
        // Some interactions use a key predicate instead of a map. Check each once before focus moves.
        let mut checked = rustc_hash::FxHashSet::default();
        for (_, def) in ed.reg.commands.iter() {
            if let CommandPlace::States(names) = &def.place {
                for name in names.iter() {
                    if !here.states.contains(name.as_str())
                        && checked.insert(name.as_str())
                        && let Some(predicate) = map::named_predicate(ed, name)
                        && resolver.predicate_holds(&predicate)
                    {
                        here.add_state(name);
                    }
                }
            }
        }
        here
    }

    pub fn add_state(&mut self, name: &str) {
        self.states.insert(Arc::from(name));
    }

    pub fn accepts(&self, def: &super::CommandDef) -> bool {
        def.offered() && (self.show_all || self.offers(&def.place))
    }

    /// Whether the command's place matches the captured site, regardless of `show_all`.
    pub fn offers(&self, place: &CommandPlace) -> bool {
        match place {
            CommandPlace::Anywhere => true,
            CommandPlace::Internal => false,
            CommandPlace::Modes(names) => names.iter().any(|n| self.modes.contains(n.as_str())),
            CommandPlace::States(names) => names.iter().any(|n| self.states.contains(n.as_str())),
        }
    }
}
