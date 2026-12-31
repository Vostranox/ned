-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- size: 100x16

-- Messages show severity icons and timestamps and fold three repeats into one row.

local t = ned.test
t.scheme "ned-adv360"
t.lua [[
  -- The start's own messages say how long it took, which changes from run to run.
  local log = ned.buffer.get("Messages")
  log:with_writable(function(buf) buf:delete(0, buf:len()) end)
  ned.message("[ned][warning] package corfu: no such unit")
  for _ = 1, 3 do ned.message("Mark set") end
  ned.option.set("notify.toasts", true) -- the picture shows the error's toast
  ned.notify("Build failed: exit 2", { level = "error" })
  ned.message("[ned][ok] init.lua loaded")
  ned.message("Quit")
]]
t.settle()
t.keys "C-c C-h e"
t.settle()
t.lua [[
  for _, w in ipairs(ned.window.list()) do
    if w.buffer.name == "Messages" then w:select() end
  end
  ned.window.delete_others()
]]
t.settle()
