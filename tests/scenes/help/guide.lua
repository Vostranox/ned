-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- size: 100x30

-- The Keys guide hides Markdown markup and highlights Lua examples.

local t = ned.test
t.scheme "ned-adv360"
t.keys "C-c C-h i"
t.type "Keys"
t.settle()
t.keys "RET"
t.settle()
t.lua [[
  for _, w in ipairs(ned.window.list()) do
    if w.buffer.name == "Help" then w:select() end
  end
  ned.window.delete_others()
]]
t.settle()
