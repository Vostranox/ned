-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- size: 32x6
-- scale: 1
-- A narrow mode line shows six agent indicators and counts the remaining two.

local t = ned.test
t.scheme "emacs"
t.lua [[ ned.opt.cursor.shape = "box" ]]
t.open(t.file("a-long-filename-that-fills-the-frame.txt", ""))
t.lua [[
  ned.opt.modeline.text_size = 100
  ned.opt.modeline.path = "name"
  for i = 1, 8 do
    local agent = ned.agents.external { kind = "claude", native_id = "worker-" .. i }
    agent:report { state = "working", source = "registry" }
  end
]]
t.settle()
local bar = t.lua [[ return ned.modeline.format() ]]
t.ok(bar:find("● ● ● ● ● ● +2", 1, true), bar)
