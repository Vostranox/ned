-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- size: 80x20

-- The command list and its selection inherit the frame's translucency.

local t = ned.test
t.scheme "ned-adv360"
t.lua [[ ned.opt.modeline.path = "name" ]]
t.open(t.file("notes.txt", "notes\nmore notes\n"))
t.lua [[
  ned.opt.prompt.layout = "list"
  ned.option.set("frame.opacity", 80)
]]
t.keys "M-x"
t.type "save"
t.advance(300)
t.settle()
