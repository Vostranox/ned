// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! `ned-complete` installs the completer. Without one, prompts read plain text.
//! The presenter owns the candidate buffers so redisplay can draw them like any other buffer.

use ned_base::PromptId;

use crate::command::args::ArgSpec;
use crate::command::def::CmdError;
use crate::cx::Cx;
use crate::editor::Editor;
use crate::registry::{RegisterError, Registrar};

pub trait PromptCompleter {
    /// Add the command picker's immediately available choices without starting a search.
    fn command_places(&self, _ed: &Editor, _here: &mut crate::command::CommandContext) {}

    fn label_changed(&self, _cx: &mut Cx<'_>, _prompt: PromptId, _label: &str) {}

    /// Redraw a line prompt's placeholder or tag after its chain was fitted to a new width.
    fn redraw_label(&self, _cx: &mut Cx<'_>, _prompt: PromptId) {}

    /// The buffer selected in a switcher, or a refusal on a row with no buffer.
    fn rename_target(&self, _ed: &Editor, _prompt: PromptId) -> Option<Result<ned_base::BufferId, CmdError>> {
        None
    }

    /// Starts a completion session for `prompt` and installs its keymap as the prompt buffer's local map.
    fn attach(&self, cx: &mut Cx<'_>, prompt: PromptId, spec: &ArgSpec) -> Result<(), CmdError>;

    fn detach(&self, cx: &mut Cx<'_>, prompt: PromptId);

    /// Hide rows and preview and stop searches. Preserve input, selection and scroll position.
    fn suspend(&self, cx: &mut Cx<'_>, prompt: PromptId) {
        let _ = (cx, prompt);
    }

    /// Restart a search if it stopped or its input changed.
    fn resume(&self, cx: &mut Cx<'_>, prompt: PromptId) {
        let _ = (cx, prompt);
    }

    /// Nested prompts follow their parent's layout unless a command run by name overrides it.
    fn card(&self, cx: &mut Cx<'_>, parent: Option<PromptId>) -> bool {
        let _ = (cx, parent);
        false
    }

    /// Task prompts must show the command before running it if the layout hides annotations.
    fn annotates(&self, _ed: &Editor, _prompt: PromptId) -> bool {
        false
    }

    /// Line prompts without candidates still receive `suspend`, `resume` and `detach`.
    fn host(&self, cx: &mut Cx<'_>, prompt: PromptId, card: bool) {
        let _ = (cx, prompt, card);
    }

    /// History needs both the frozen search query and the filter when the buffer holds only the filter.
    fn whole_input(&self, ed: &Editor, prompt: PromptId) -> Option<String> {
        let _ = (ed, prompt);
        None
    }

    /// Return `false` to let the caller set the buffer input.
    fn set_whole_input(&self, cx: &mut Cx<'_>, prompt: PromptId, input: &str) -> bool {
        let _ = (cx, prompt, input);
        false
    }
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}
