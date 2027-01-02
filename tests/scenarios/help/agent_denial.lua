-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox

local t = ned.test
t.scheme "ned-adv360"
t.lua [[
  ned.keys.unset("agent-conversation", "C-c C-d")
  ned.keys.set("agent-conversation", "<f9>", ned.cmd.agents.deny)
  ned.keys.unset("on-agent-permission", "RET")
  ned.keys.set("on-agent-permission", "<f8>", ned.cmd.agents.answer)
]]
t.keys "<f1> i agents RET"
t.settle()
local guide = t.buffer "Help"
t.eq(guide:match("always allow or `([^`]+)` to deny"), "<f9>")
t.eq(guide:match("arrow keys and press `([^`]+)`"), "<f8>")
