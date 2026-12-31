-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

ned.keymap.set_many("prompt", {
  ["<down>"] = ned.cmd.prompt.history_next,
  ["<up>"]   = ned.cmd.prompt.history_previous,
  ["C-RET"]  = ned.cmd.prompt.submit,
  ["C-j"]    = ned.cmd.prompt.submit,
  ["M-RET"]  = ned.cmd.prompt.submit,
  ["M-n"]    = ned.cmd.prompt.history_next,
  ["M-p"]    = ned.cmd.prompt.history_previous,
  -- Indentation would try to edit the read-only label.
  ["TAB"]    = ned.cmd.complete.at_point,
  ["C-."]    = ned.cmd.act.at_point,
  ["C-]"]    = ned.cmd.prompt.abort_all,
  -- Without these the prompt would start a second search.
  ["C-r"]    = { cmd = ned.cmd.isearch.edit_backward, when = "isearch.editing_string" },
  ["C-s"]    = { cmd = ned.cmd.isearch.edit_forward, when = "isearch.editing_string" },

  ["<remap> <move.down>"]          = ned.cmd.prompt.history_next,
  ["<remap> <move.up>"]            = ned.cmd.prompt.history_previous,
  ["<remap> <keyboard.quit_dwim>"] = ned.cmd.prompt.abort,
})

ned.keymap.set("prompt:shell-command", "TAB", ned.cmd.complete.at_point)

ned.keymap.set_many("prompt:compile-command", {
  ["M-."] = ned.cmd.compile.prompt_root,
  ["M-d"] = ned.cmd.compile.prompt_dir,
})

ned.keymap.set_many("prompt:background-command", {
  ["M-."] = ned.cmd.shell.prompt_root,
  ["M-d"] = ned.cmd.shell.prompt_dir,
})

ned.keymap.set_many("picker", {
  ["<down>"]    = ned.cmd.completion.next,
  ["<up>"]      = ned.cmd.completion.previous,
  ["C-RET"]     = ned.cmd.prompt.submit_input,
  ["C-j"]       = ned.cmd.prompt.submit_input,
  ["RET"]       = ned.cmd.prompt.submit_input,
  ["TAB"]       = ned.cmd.completion.insert,
  ["C-M-S-v"]   = ned.cmd.picker.preview_scroll_up,
  ["C-M-v"]     = ned.cmd.picker.preview_scroll_down,
  ["M-<next>"]  = ned.cmd.picker.preview_scroll_down,
  ["M-<prior>"] = ned.cmd.picker.preview_scroll_up,
  ["M-P"]       = ned.cmd.picker.preview_toggle,

  ["<remap> <clipboard.copy>"]                  = ned.cmd.completion.copy,
  ["<remap> <edit.copy_region>"]                = ned.cmd.completion.copy,
  ["<remap> <move.buffer_end>"]                 = ned.cmd.completion.last,
  ["<remap> <move.buffer_start>"]               = ned.cmd.completion.first,
  ["<remap> <move.down>"]                       = ned.cmd.completion.next,
  ["<remap> <move.page_down>"]                  = ned.cmd.completion.page_next,
  ["<remap> <move.page_up>"]                    = ned.cmd.completion.page_previous,
  ["<remap> <move.paragraph_backward>"]         = ned.cmd.completion.group_previous,
  ["<remap> <move.paragraph_forward>"]          = ned.cmd.completion.group_next,
  ["<remap> <move.up>"]                         = ned.cmd.completion.previous,
  ["<remap> <prompt.input_start>"]              = ned.cmd.completion.first,
  ["<remap> <prompt.next_line_or_history>"]     = ned.cmd.completion.next,
  ["<remap> <prompt.previous_line_or_history>"] = ned.cmd.completion.previous,
  ["<remap> <view.page_down>"]                  = ned.cmd.completion.page_next,
  ["<remap> <view.page_up>"]                    = ned.cmd.completion.page_previous,
})

ned.keymap.set_many("picker-sources", {
  ["<backspace>"] = ned.cmd.prompt.narrow_delete,
  ["C-,"]         = ned.keymap.ref("picker-sources-prefix"),
})

ned.keymap.set_many("picker-sources-prefix", {
  ["C-,"]         = ned.cmd.prompt.narrow,
  ["[printable]"] = ned.cmd.prompt.narrow,
})

ned.keymap.set("picker:commands", "<f6>", ned.cmd.command.toggle_show_all)

ned.keymap.set("picker:file-search", "C-SPC", ned.cmd.prompt.refine)

ned.keymap.set_many("picker:help-search", {
  ["TAB"]       = ned.cmd.picker.chip_next,
  ["<backtab>"] = ned.cmd.picker.chip_previous,
  -- Zero selects all kinds.
  ["M-0"]       = { cmd = ned.cmd.picker.chip, args = { 0 } },
  ["M-1"]       = { cmd = ned.cmd.picker.chip, args = { 1 } },
  ["M-2"]       = { cmd = ned.cmd.picker.chip, args = { 2 } },
  ["M-3"]       = { cmd = ned.cmd.picker.chip, args = { 3 } },
  ["M-4"]       = { cmd = ned.cmd.picker.chip, args = { 4 } },
  ["M-5"]       = { cmd = ned.cmd.picker.chip, args = { 5 } },
  ["M-6"]       = { cmd = ned.cmd.picker.chip, args = { 6 } },
  ["M-7"]       = { cmd = ned.cmd.picker.chip, args = { 7 } },
  ["M-8"]       = { cmd = ned.cmd.picker.chip, args = { 8 } },
  ["M-9"]       = { cmd = ned.cmd.picker.chip, args = { 9 } },
})

ned.keymap.set_many("picker:live", {
  ["M-K"] = ned.cmd.live.close_finished,
  ["M-R"] = ned.cmd.buffer.rename,
  ["M-k"] = ned.cmd.live.kill,
})

ned.keymap.set("picker:pins", "C-.", ned.cmd.pin.act)

-- project.run_task_edit swaps run and edit unless the picker hides commands.
ned.keymap.set("picker:tasks", "M-e", ned.cmd.project.run_task_alternate)

ned.keymap.set("picker:frequent-dirs", "M-RET", ned.cmd.zoxide.accept_in_terminal)

-- This prompt opens when prompt.completion_ui is "list".
ned.keymap.set("picker:completions", "TAB", ned.cmd.prompt.submit_input)

-- C-g still cancels through the binding in core.lua.
ned.keymap.set_many("question", {
  ["[printable]"] = ned.cmd.prompt.read_key,
  ["[t]"]         = ned.cmd.prompt.read_key,
})

ned.keymap.set_many("question:yes-no-all", {
  ["y"]           = ned.cmd.question.yes,
  ["Y"]           = ned.cmd.question.yes,
  ["SPC"]         = ned.cmd.question.yes,
  ["n"]           = ned.cmd.question.no,
  ["N"]           = ned.cmd.question.no,
  ["DEL"]         = ned.cmd.question.no,
  ["<backspace>"] = ned.cmd.question.no,
  ["<delete>"]    = ned.cmd.question.no,
  ["!"]           = ned.cmd.question.all,
  ["."]           = ned.cmd.question.last,
  ["q"]           = ned.cmd.question.stop,
  ["ESC"]         = ned.cmd.question.stop,
  ["RET"]         = ned.cmd.question.stop,
  ["<kp-enter>"]  = ned.cmd.question.stop,
})

ned.keymap.set_many("question:replace", {
  [","]   = ned.cmd.replace.act_and_show,
  ["?"]   = ned.cmd.replace.help,
  ["C-]"] = ned.cmd.prompt.abort,
  ["C-h"] = ned.cmd.replace.help,
  ["C-l"] = ned.cmd.replace.recenter,
  ["E"]   = ned.cmd.replace.edit_exact,
  ["U"]   = ned.cmd.replace.undo_all,
  ["^"]   = ned.cmd.replace.back,
  ["e"]   = ned.cmd.replace.edit,
  ["u"]   = ned.cmd.replace.undo,
})

ned.keymap.set("question:unsaved-changes", "s", ned.cmd.buffer.kill_save)

ned.keymap.set_many("question:compile-running", {
  ["k"] = ned.cmd.compile.busy_kill,
  ["n"] = ned.cmd.compile.busy_another,
})

-- Automatic questions leave ordinary text and editing keys with the window.
ned.keymap.set_many("question:offer", {
  ["C-]"] = ned.cmd.prompt.abort,
  ["ESC"] = ned.cmd.prompt.abort,
  ["M-y"] = ned.cmd.question.yes,
  ["M-n"] = ned.cmd.question.no,
  ["M-v"] = ned.cmd.project.trust_view,
})

-- A command asking for trust also requires a deliberate approval.
ned.keymap.set_many("question:trust-project", {
  ["C-]"] = ned.cmd.prompt.abort,
  ["ESC"] = ned.cmd.prompt.abort,
  ["M-y"] = ned.cmd.question.yes,
  ["SPC"] = ned.cmd.prompt.read_key,
  ["Y"]   = ned.cmd.prompt.read_key,
  ["v"]   = ned.cmd.project.trust_view,
  ["y"]   = ned.cmd.prompt.read_key,
})

-- An unbound key names a slot. C-g still cancels.
ned.keymap.set_many("question:pin-key", {
  ["<backspace>"] = ned.cmd.pin.slot_none,
  ["DEL"]         = ned.cmd.pin.slot_none,
  ["SPC"]         = ned.cmd.pin.slot_list,
})

ned.keymap.set_many("question:pin-action", {
  ["d"] = ned.cmd.pin.act_delete,
  ["r"] = ned.cmd.pin.act_rename,
  ["s"] = ned.cmd.pin.act_slot,
})

ned.keymap.set_many("yes-or-no", {
  ["y"]            = ned.cmd.prompt.answer_yes,
  ["Y"]            = ned.cmd.prompt.answer_yes,
  ["SPC"]          = ned.cmd.prompt.answer_yes,
  ["!"]            = ned.cmd.prompt.answer_yes,
  [","]            = ned.cmd.prompt.answer_yes,
  ["."]            = ned.cmd.prompt.answer_yes,
  ["n"]            = ned.cmd.prompt.answer_no,
  ["N"]            = ned.cmd.prompt.answer_no,
  ["DEL"]          = ned.cmd.prompt.answer_no,
  ["<delete>"]     = ned.cmd.prompt.answer_no,
  ["<deletechar>"] = ned.cmd.prompt.answer_no,
  -- prompt.refuse asks the question again.
  ["RET"]          = ned.cmd.prompt.refuse,
  ["TAB"]          = ned.cmd.prompt.refuse,
  ["[printable]"]  = ned.cmd.prompt.refuse,
  ["ESC"]          = ned.cmd.prompt.abort,
  ["C-]"]          = ned.cmd.prompt.abort,
})
