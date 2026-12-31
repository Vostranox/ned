-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- size: 100x30
-- The floating switcher skips hidden buffers and the file already visible in the side window.

local t = ned.test
t.scheme "ned-adv360"
t.file(".project", "")
local index = t.file("index.md", "# Index\n")
local notes = t.file("notes.md", "# Notes\n")
local reference = t.file("reference.md", "# Reference\n")
t.open(reference)
t.lua [[
  main = ned.window.current()
  ned.display_buffer(main.buffer, "side", { side = "right", width = 28, dedicated = true, select = false })
]]
t.open(notes)
t.lua [[ main:set_buffer(ned.buffer.get("reference.md")) ]]
t.lua [[ main:set_buffer(ned.buffer.get("scratch")) ]]
t.open(index)
t.lua [[ ned.opt.prompt.command_layouts = { ["buffer.switch"] = "float" } ]]

t.keys "C-x b"
t.settle()
t.eq(t.lua("return ned.picker.session().current"), "notes.md")
