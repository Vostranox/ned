-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- An insertion belongs to the window and buffer from which the picker was opened.
local t = ned.test
t.scheme "ned-adv360"
t.file(".project", "")
t.file("roof.txt", "plan\n")
t.open(t.file("first.md", "order\n"))
t.keys "C-x t 2"
t.open(t.file("other.md", "keep\n"))
t.lua [[ owner = ned.window.current() ]]

local function pick()
  t.keys "M-s"
  t.type "roof"
  t.advance(300)
  t.settle()
  t.eq(t.lua [[ return ned.picker.session().current ]], "roof.txt")
end

pick()
t.lua [[ ned.tab.select(1) ]]
t.keys "C-. I"
t.settle()
t.expect_text("other.md", "keep\n")
t.expect_text("first.md", "order\n")

t.lua [[ ned.tab.select(2) ]]
pick()
t.lua [[ owner:set_buffer(ned.buffer.get("first.md")) ]]
t.keys "C-. i"
t.settle()
t.expect_text("first.md", "order\n")
t.expect_text("other.md", "keep\n")

-- A window preview gives the original buffer back before insertion.
t.lua [[
  owner:set_buffer(ned.buffer.get("other.md"))
  ned.opt.prompt.command_layouts = { ["file.find_project"] = { layout = "list", preview = true } }
]]
pick()
t.eq(t.lua [[ return owner.buffer.name ]], "preview: roof.txt")
t.keys "C-. I"
t.settle()
t.expect_text("other.md", "roof.txtkeep\n")
