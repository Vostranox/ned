-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- The loadable subset of the Emacs bindings in ned/lua/user/keys.lua.
ned.command.define("user.insert_date", {
  doc = "Insert today's date as YYYY-MM-DD.",
  run = function(cx) cx.buffer:insert(os.date("%F")) end,
})
ned.keymap.set("global", "C-c w", "whitespace.toggle")
ned.keymap.set("global", "C-c d", "user.insert_date")
ned.keymap.set("global-override", "C-;", "jump.char_timer")

ned.keymap.define("leader", { doc = "SPC opens the leader in normal and special states, C-x C-o everywhere." })
ned.keymap.set("global", "C-x C-o", ned.keymap.ref("leader"))

ned.keymap.set("global", "C-x C-z", ned.keymap.ref("normal"))
ned.keymap.set_many("normal", {
  SPC = ned.keymap.ref("leader"), ["ESC"] = "keyboard.quit_dwim",
  y = "move.visual_line_start", u = "move.indentation", i = "move.visual_line_end",
  o = "clipboard.paste", O = "edit.yank_pop",
  j = "move.left", k = "move.down", l = "move.up", [";"] = "move.right",
  J = "edit.join_previous", K = "edit.open_line_below", L = "edit.open_line_above", [":"] = "edit.join_next",
  n = "select.line", m = "select.word", ["."] = "move.paragraph_backward", [","] = "move.paragraph_forward",
  ["/"] = "select.paragraph", w = "clipboard.copy", e = "move.word_backward", r = "move.word_forward",
  t = "undo.undo", T = "undo.redo", a = "mark.set", s = "mark.exchange",
  d = "modal.insert", f = "modal.insert_replace", ["g g"] = "goto.line", ["g h"] = "jump.line",
  z = "edit.kill_word", x = "edit.kill_whole_line", v = "edit.kill_region_or_line",
  b = "select.rectangle_toggle",
})
ned.keymap.set_many("special", {
  SPC = ned.keymap.ref("leader"), ["ESC"] = "keyboard.quit_dwim",
  j = "move.down", k = "move.up",
})
