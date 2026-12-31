-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- size: 100x26
-- The next page of Emacs rectangle key hints includes string insertion.

local t = ned.test
t.scheme "emacs"
t.lua [[
  ned.opt.modeline.path = "name"
  ned.opt.keys.key_hints = true
]]
t.open(t.file("roster.txt", "Mon  Room 10\nTue  Room 20\nWed  Room 30\n"))
t.keys "C-SPC C-n C-n C-f C-f C-f C-x r"
t.advance(1200)
t.settle()
local hints = t.buffer "key-hints" or ""
if hints:find("[1 of ", 1, true) and not hints:find("edit.string_rectangle", 1, true) then
  t.keys "C-h n"
  t.settle()
end
t.ok((t.buffer "key-hints" or ""):find("edit.string_rectangle", 1, true), t.screen())
t.eq(t.lua [[ return ned.option.get("modeline.path") ]], "name")
t.ok(not t.screen():find("/roster.txt", 1, true), "the modeline includes a directory")
