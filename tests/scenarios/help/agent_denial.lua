-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

local t = ned.test
t.scheme "ned-adv360"
t.lua [[
  ned.keys.unset("agent-conversation", "C-c C-d")
  ned.keys.set("agent-conversation", "<f9>", ned.cmd.agents.deny)
]]
t.keys "<f1> i agents RET"
t.settle()
t.eq(t.buffer("Help"):match("always allow or `([^`]+)` to deny"), "<f9>")
