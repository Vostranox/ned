-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: clip
-- Undoing an OSC 52 copy restores rectangular selections and external text with their original shapes.

local t = ned.test
if t.term.engine() ~= "ghostty" then return end
t.area_keys()
t.config [[
  ned.keymap.set("global", "<f6>", "notify.act")
  ned.keymap.set("global", "<f7>", "clipboard.paste")
  ned.keymap.set("global", "<f8>", "select.rectangle_toggle")
]]
local file = "columns.txt"
t.open(t.file(file, "abc\ndef"))
t.keys "M-< C-f <f8> C-n C-f M-w"
t.ext("clip", "wait_for", "b\ne")

local function copy_and_undo(previous)
  local cmd = t.recorder(t.file("undo.log", ""), "\\e]52;c;YWdlbnQ=\\a")
  t.lua(("ned.terminal.open { cmd = %s, placement = 'window' }"):format(t.source(cmd)))
  t.ext("clip", "wait_for", "agent")
  t.lua(("ned.window.current():set_buffer(ned.buffer.get(%q))"):format(file))
  t.keys "<f6> u n d o RET"
  t.ext("clip", "wait_for", previous)
  t.keys "M-< <f7>"
  t.ext("clip", "wait")
end

copy_and_undo("b\ne")
t.eq(t.buffer(file), "babc\nedef", "Undo restores both rectangle rows at the insertion column")

t.ext("clip", "copy_elsewhere", "x\ny")
copy_and_undo("x\ny")
t.eq(t.buffer(file), "x\nybabc\nedef", "Undo restores another application's text as a linear paste")
