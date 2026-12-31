-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Rewriting strings.lua with keys-to-handles must produce handles.lua, including its comment.

local map = {
  ["a"]                         = ned.cmd.file.find,
  ["b"]                         = { cmd = ned.cmd.edit.kill_word, prefix = -1 },
  ["c"]                         = { cmd = ned.cmd.search.forward, args = { true } },
  ["d"]                         = { cmd = ned.cmd.move.line_end, when = "list.browsing" },
  ["e"]                         = "undefined",
  ["f"]                         = false,
  ["g"]                         = ned.keymap.ref("lua-cmd:prefix"),
  ["<remap> <move.line_start>"] = ned.cmd.move.buffer_start,
}
for _, digit in ipairs({ "1", "2" }) do
  map["C-" .. digit] = ned.cmd.prefix.digit
end
ned.keymap.set_many("lua-cmd:test", map)
ned.keymap.set("lua-cmd:prefix", "x", ned.cmd.undo.undo) -- "undo.redo" in a comment stays
ned.keymap.global("C-c C-M-x", { cmd = ned.cmd.edit.kill_word, prefix = "C-u" })
