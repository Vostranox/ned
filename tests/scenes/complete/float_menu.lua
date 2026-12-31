-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- size: 100x30

-- The completion settings card shows the prompt layout choices over the editor.

local t = ned.test
t.scheme "ned-adv360"
t.file(".project", "")
t.open(t.file("notes.txt", "notes\n"))
t.lua [[
  ned.opt.prompt.layout = "float"
]]
t.keys "M-x"
t.type "settings.menu"
t.keys "RET"
t.settle()
t.keys "c"
t.settle()
