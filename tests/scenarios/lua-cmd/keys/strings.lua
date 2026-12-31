-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Rewriting strings.lua with keys-to-handles must produce handles.lua, including its comment.

local map = {
  ["a"]                         = "file.find",
  ["b"]                         = { cmd = "edit.kill_word", prefix = -1 },
  ["c"]                         = { cmd = "search.forward", args = { true } },
  ["d"]                         = { cmd = "move.line_end", when = "list.browsing" },
  ["e"]                         = "undefined",
  ["f"]                         = false,
  ["g"]                         = ned.keymap.ref("lua-cmd:prefix"),
  ["<remap> <move.line_start>"] = "move.buffer_start",
}
for _, digit in ipairs({ "1", "2" }) do
  map["C-" .. digit] = "prefix.digit"
end
ned.keymap.set_many("lua-cmd:test", map)
ned.keymap.set("lua-cmd:prefix", "x", "undo.undo") -- "undo.redo" in a comment stays
ned.keymap.global("C-c C-M-x", { cmd = "edit.kill_word", prefix = "C-u" })
