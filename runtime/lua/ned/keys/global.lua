-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- C-g, C-x C-c and M-x are in core.lua, F1 in help.lua. Every other key that works everywhere is the scheme's.
ned.keymap.set_many("global", {
  ["<left>"]       = ned.cmd.move.left,
  ["<right>"]      = ned.cmd.move.right,
  ["<up>"]         = ned.cmd.move.up,
  ["<down>"]       = ned.cmd.move.down,
  ["<home>"]       = ned.cmd.move.line_start,
  ["<end>"]        = ned.cmd.move.line_end,
  ["<prior>"]      = ned.cmd.view.page_up,
  ["<next>"]       = ned.cmd.view.page_down,
  ["<deletechar>"] = ned.cmd.edit.delete_char,
  ["RET"]          = ned.cmd.edit.newline,
  ["TAB"]          = ned.cmd.edit.indent_for_tab,
  ["DEL"]          = ned.cmd.edit.delete_backward_char,

  ["<remap> <edit.kill_line>"]  = { cmd = ned.cmd.edit.kill_visual_line, when = "view.visual_line" },
  ["<remap> <move.line_end>"]   = { cmd = ned.cmd.move.visual_line_end, when = "view.visual_line" },
  ["<remap> <move.line_start>"] = { cmd = ned.cmd.move.visual_line_start, when = "view.visual_line" },
})

-- Single-key prompts handle ESC themselves.
ned.keymap.set_many("insert", {
  ["ESC"] = { cmd = ned.cmd.modal.insert_exit, when = "modal.leaves_insert" },
})
