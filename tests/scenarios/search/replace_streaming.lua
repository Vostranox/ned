-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Query replacement ignores matches inserted during a background scan.

local t = ned.test
t.area_keys()

t.lua [[
  local b = ned.buffer.create { name = "log", text = ("lines of output\n"):rep(400000) .. "#" }
  log_window = ned.window.current()
  log_window:set_buffer(b)
]]

-- The change hook inserts a match during the next scan.
local function replace_first(needle)
  t.lua(([[
    local b = log_window.buffer
    b:insert(0, %q)
    log_window:set_selections({0})
  ]]):format(needle))
  t.keys "M-%"
  t.type(needle)
  t.keys "RET x RET"
  t.lua(([[
    local b = log_window.buffer
    changed = false
    b:on("buffer.changed", function()
      b:insert(2, %q)
      changed = true
    end, { once = true })
  ]]):format(needle))
  t.keys "y"
  t.settle()
  t.eq(t.lua "return changed", true)
end

replace_first("#")
t.eq(t.lua "return log_window:selections()[1].head", t.lua "return log_window.buffer:len()",
     "query replace offers the mapped hit")
t.keys "q"
replace_first("~")
t.expect_echo "Replaced 1 occurrence"
