-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- User keys run immediately while an agent's commands wait in order.
-- ext: api

local t = ned.test
t.area_keys()
t.config [[
  ned.command.define("test.slow", { doc = "Waits 5 s, then inserts S.", flags = { "agent_safe" },
    run = function(cx) ned.message("slow started"); ned.sleep(5000); cx.buffer:insert("S") end })
  ned.command.define("test.fast", { doc = "Inserts F.", flags = { "agent_safe" },
    run = function(cx) cx.buffer:insert("F") end })
]]
t.api.start()
local agent = t.api.client { class = "agent" }
local slow = t.api.send(agent, "command.run", { name = "test.slow" })
local fast = t.api.send(agent, "command.run", { name = "test.fast" })
t.ok(t.api.wait_screen("slow started", 5000), "the agent's command started")
t.eq(t.api.poll(slow), nil, "the agent's command awaits")
t.keys "u"
t.expect_text("scratch", "u")
t.eq(t.api.poll(slow), nil, "the agent's command still awaits")
t.eq(t.api.poll(fast), nil, "the agent's second command waits for its first")
t.advance(5000)
t.ok(t.api.wait(slow, 5000).result, "the slow command ended")
t.ok(t.api.wait(fast, 5000).result, "then the fast one")
t.expect_text("scratch", "uSF")
