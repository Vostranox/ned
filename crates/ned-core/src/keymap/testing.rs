// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::path::PathBuf;

use ned_base::{BufferId, UnitId, ViewId};
use ned_display::{RouteEpoch, parse_keys};
use ned_text::Text;

use super::map::{self, Binding};
use super::resolve::{LookupOpts, Outcome, lookup_in};
use crate::buffer::BufferSpec;
use crate::command::args::Args;
use crate::command::def::{CmdResult, CommandDef, Handler};
use crate::command::invocation::Invocation;
use crate::cx::Cx;
use crate::editor::Editor;
use crate::modal::state;
use crate::registry::{OwnerClass, Registrar};

pub(crate) struct Fixture {
    pub(crate) ed: Editor,
    unit: UnitId,
}

fn noop(_cx: &mut Cx<'_>, _inv: &Invocation, _args: &Args) -> CmdResult {
    Ok(())
}

impl Fixture {
    pub(crate) fn new() -> Fixture {
        let mut ed = Editor::new(RouteEpoch::new());
        let core = ed.units.open("ned-core");
        crate::install(&mut Registrar::new(&mut ed, core, OwnerClass::Base)).expect("the core registers");
        ed.start(PathBuf::from("/"), (640, 480), 1.0);
        let unit = ed.units.open("test");
        Fixture { ed, unit }
    }

    pub(crate) fn reg(&mut self, class: OwnerClass) -> Registrar<'_> {
        Registrar::new(&mut self.ed, self.unit, class)
    }

    pub(crate) fn commands(&mut self, names: &[&str]) {
        for name in names {
            self.reg(OwnerClass::Base)
                .command(CommandDef::anywhere(name, "A test command.", Handler::Sync(noop)))
                .expect("a new command");
        }
    }

    pub(crate) fn bind(&mut self, class: OwnerClass, map: &str, keys: &str, binding: Binding) {
        map::bind(&mut self.reg(class), map, keys, binding).expect("a binding");
    }

    pub(crate) fn key(&mut self, map: &str, keys: &str, name: &str) {
        self.bind(OwnerClass::Base, map, keys, Binding::command(name));
    }

    pub(crate) fn view(&self) -> ViewId {
        self.ed
            .focused_frame()
            .and_then(|f| self.ed.focused_view(f))
            .expect("a window")
    }

    pub(crate) fn buffer(&self) -> BufferId {
        self.ed.views[self.view()].buffer
    }

    pub(crate) fn show_text(&mut self, text: &str) -> BufferId {
        let spec = BufferSpec {
            text: Text::from(text),
            ..BufferSpec::scratch("text")
        };
        let buffer = self.ed.create_buffer(spec);
        let view = self.view();
        self.ed.show_buffer(view, buffer);
        buffer
    }

    pub(crate) fn enter(&mut self, name: &str) {
        let id = state::named(&self.ed, name).expect("a state");
        let buffer = self.buffer();
        let entered = crate::mode::activate::next_activation(&mut self.ed);
        if let Some(b) = self.ed.buffers.get_mut(buffer) {
            b.modal.state = id;
            b.modal.entered = entered;
        }
    }

    pub(crate) fn resolve(&self, keys: &str) -> String {
        self.resolve_with(keys, LookupOpts::default())
    }

    pub(crate) fn resolve_with(&self, keys: &str, opts: LookupOpts) -> String {
        let seq = parse_keys(keys).expect("keys");
        match lookup_in(&self.ed, self.view(), seq.keys(), opts).outcome {
            Outcome::Command(id) => self.ed.reg.commands.get(id).expect("a command").name.to_string(),
            Outcome::Prefix => "prefix".to_owned(),
            Outcome::Undefined => "undefined".to_owned(),
            Outcome::Unknown(name) => format!("unknown {name}"),
            Outcome::Aborted => "aborted".to_owned(),
        }
    }
}
