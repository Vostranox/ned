-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- size: 100x30

-- The floating command palette shows the current candidate and its key binding.

local t = ned.test
t.scheme "ned-adv360"
t.file(".project", "")
t.open(t.file("notes.txt", "notes\n"))
t.lua [[
  ned.opt.prompt.layout = "float"
]]
t.keys "M-x"
t.settle()
t.type "window split"
t.advance(300)
t.settle()
t.keys "C-n"
t.advance(300)
t.settle()
