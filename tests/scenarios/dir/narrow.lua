-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

local t = ned.test
t.scheme "emacs"
local apple = t.file("fruit/apple.txt", "")
local banana = t.file("fruit/banana.txt", "")
t.file("fruit/cherry.txt", "")
t.lua(("ned.dir.open(%q)"):format(apple:match("(.+)/")))
t.settle()
local function here()
  return t.lua [[
    local v = ned.view.current()
    return ned.dir.entry_at(v.buffer, v:selections()[1].head).path
  ]]
end
t.lua [[
  local v = ned.view.current()
  v:set_selections({assert(v.buffer:text():find("banana.txt", 1, true)) - 1})
]]
t.keys "/"
t.type "apple"
t.settle()
t.keys "C-g"
t.settle()
t.eq(here(), banana, "cancelling the filter restores the selected file")
t.keys "S-SPC"
t.eq(here(), apple, "Shift-Space moves up")
t.keys "SPC"
t.eq(here(), banana, "Space moves down")
