-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- size: 80x24

-- The completion popup has a minimum width of 280 px and highlights the first candidate.

local t = ned.test
t.scheme "ned-adv360"
-- Hide the fixture directory because its process ID changes on every run.
t.lua [[ ned.opt.modeline.path = "name" ]]
t.open(t.file("work.rs", "fn compute() {}\nfn counter() {}\nfn main() {\n    co\n}\n"))
t.lua [[
  local v = ned.view.current()
  v:set_selections({ v.buffer:pos({ line = 4, col = 6 }) })
]]
t.keys "C-f"
t.settle()
