-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Actionable notifications use the echo area and restore an interrupted prompt.

local t = ned.test
t.area_keys()
t.lua [[
  undone = 0
  local undo = { label = "undo", run = function() undone = undone + 1 end }
  ned.notify("sh copied 2 B to the clipboard", { actions = { undo } })
]]
t.expect_echo "sh copied 2 B to the clipboard  [undo]  (M-x notify.act)"
t.eq(t.lua "return #ned.view.list()", 1, "no toast")
t.keys "M-x notify.act RET undo RET"
t.eq(t.lua "return undone", 1, "notify.act ran the action")
t.keys "M-x notify.act RET"
t.expect_echo "No notification offers an action"

t.lua [[
  ned.keymap.set("global", "<f6>", "notify.act")
  ned.notify("sh copied 2 B to the clipboard", { actions = { { label = "undo", run = function() undone = undone + 1 end } } })
]]
t.expect_echo "sh copied 2 B to the clipboard  [undo]  (<f6>)"
t.keys "<f6>"
t.type "undo"
t.keys "RET"
t.eq(t.lua "return undone", 2)

t.keys "M-x"
t.type "notify.dis"
t.lua [[ ned.notify("build finished") ]]
t.expect_echo "build finished"
t.ok(t.screen():find("build finished", 1, true), t.screen())
t.advance(2000)
t.expect_echo(nil)
t.ok(t.screen():find("notify.dis", 1, true), "the prompt is back: " .. t.screen())
t.type "miss"
t.keys "RET"
t.expect_messages "^build finished$"
