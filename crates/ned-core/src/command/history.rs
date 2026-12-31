// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Each prompt has its own history. Only outermost calls update it, in start order even when
//! background commands finish late. Execute and successful repeat record their target.

use ned_base::{CommandId, InvocationId, PromptId};
use ned_text::UndoLimits;

use super::args::Args;
use super::invocation::Prefix;
use crate::editor::Editor;
use crate::registry::{RegisterError, Registrar};

#[derive(Clone, Copy, Debug)]
struct AmalgamationRun {
    command: CommandId,
    first: InvocationId,
    commands: u8,
}

pub type Repeatable = (CommandId, Prefix, Args);

#[derive(Clone, Debug, Default)]
pub struct CommandHistory {
    pub last_command: Option<CommandId>,
    pub last_repeatable: Option<Repeatable>,
    pub(super) last_from: InvocationId,
    repeatable_from: InvocationId,
    run: Option<AmalgamationRun>,
}

#[derive(Clone, Debug, Default)]
pub struct CommandLoop {
    pub outside: CommandHistory,
    pub next_invocation: InvocationId,
}

impl CommandLoop {
    pub fn new_invocation(&mut self) -> InvocationId {
        let id = self.next_invocation;
        self.next_invocation = id.next();
        id
    }
}

impl CommandHistory {
    /// Ignore commands started before `first`, even if they completed later.
    pub fn last_since(&self, first: InvocationId) -> Option<CommandId> {
        self.last_command.filter(|_| self.last_from >= first)
    }

    /// A command that outlives its prompt has no history to update.
    pub fn of(ed: &mut Editor, prompt: Option<PromptId>) -> Option<&mut Self> {
        match prompt {
            Some(id) => crate::prompt::buffer::command_history(ed, id),
            None => Some(&mut ed.cmdloop.outside),
        }
    }

    pub(crate) fn ended(&mut self, inv: InvocationId, command: CommandId, ran: Option<&Repeatable>) {
        if inv >= self.last_from {
            self.last_command = Some(command);
            self.last_from = inv;
        }
        if let Some(ran) = ran
            && inv >= self.repeatable_from
        {
            self.last_repeatable = Some(ran.clone());
            self.repeatable_from = inv;
        }
    }

    pub(super) fn clear_repeat(&mut self, inv: InvocationId) {
        if inv >= self.repeatable_from {
            self.last_repeatable = None;
            self.repeatable_from = inv;
        }
    }

    /// The first invocation owns the undo node. `amalgamate` counts additional commands.
    /// Even a motion between edits breaks the run.
    pub fn amalgamate(&mut self, command: CommandId, inv: InvocationId) -> InvocationId {
        let repeated = self.last_command == Some(command);
        let limit = UndoLimits::default().amalgamate;
        match &mut self.run {
            Some(run) if repeated && run.command == command && run.commands <= limit => {
                run.commands += 1;
                run.first
            }
            _ => {
                self.run = Some(AmalgamationRun {
                    command,
                    first: inv,
                    commands: 1,
                });
                inv
            }
        }
    }

    pub fn end_run(&mut self) {
        self.run = None;
    }
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}
