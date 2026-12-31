-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: proc, term

-- Replay a Claude turn through its terminal, inspect the evidence, then visit and
-- answer a permission request. Acknowledging the result leaves the terminal quiet.

local t = ned.test
t.area_keys()
if t.term.engine() ~= "ghostty" then
  print("agents/detection: this build has no terminal engine")
  return
end
local fake = t.root() .. "/tests/data/agents/claude"
t.lua(([[
  ned.spawn(function()
    _G.agent = ned.agents.start { kind = "claude", argv = %s, cwd = %q,
                                  placement = "hidden", wait = false }
  end)
]]):format(t.source(t.stand_in(fake)), t.tmp()))
t.settle()
local name = t.lua [[ return agent:buffer().name ]]
t.eq(name, "tmp/claude")
t.ok(t.term.wait_screen(name, "? for shortcuts", 10000), "the agent draws its prompt box")

local function reach(state)
  for _ = 1, 400 do
    if t.lua [[ return agent:state() ]] == state then
      return
    end
    t.advance(250)
    t.term.wait_screen(name, "never shown", 20)
  end
  t.ok(false, ("the agent never showed %s; it shows %s"):format(tostring(state), tostring(t.lua [[ return agent:state() ]])))
end

reach "idle"
t.eq(t.lua [[ return ned.window.side("left") ]], nil, "starting an agent leaves Live closed")
t.lua [[ ned.spawn(function() _G.why = agent:explain() end) ]]
t.settle()
t.eq(t.lua [[ return why.state ]], "idle")
t.eq(t.lua [[ return why.visible_idle ]], true, "the prompt box decides")

t.lua [[
  ned.spawn(function()
    waited = agent:wait { until_state = {}, timeout_ms = 1000 }
    local ok, result = pcall(agent.prompt, agent, "hello 3s", { wait = true, until_state = {} })
    prompted = ok and result or tostring(result)
  end)
]]
-- Settling can skip the deadline before the child sees the submission.
t.eq(t.lua "return waited", "idle", "an empty list takes the normal wait states")
t.advance(300)
for _ = 1, 400 do
  if t.lua [[ return agent:state() ]] == "working" then break end
  t.advance(10)
  t.proc.run("sleep", "0.02")
end
t.eq(t.lua [[ return agent:state() ]], "working", "the agent took the prompt")
reach "done"
t.advance(250)
t.eq(t.lua "return prompted", "done", "a waiting prompt uses the same default")
t.expect_messages "tmp/claude finished"

t.lua [[ ned.spawn(function() agent:prompt("ask before you clean") end) ]]
t.advance(300)
reach "blocked"
t.lua [[ ned.spawn(function() _G.why = agent:explain() end) ]]
t.settle()
t.eq(t.lua [[ return why.visible_blocker ]], true, "the dialog is in sight")
t.lua [[ ned.spawn(function() _G.refused = select(2, pcall(agent.prompt, agent, "more")) end) ]]
t.settle()
t.ok(t.lua [[ return tostring(refused):find("blocked", 1, true) ~= nil ]], "a blocked agent takes no prompt")

t.keys "M-x agents.next_waiting RET"
t.eq(t.lua [[ return ned.buffer.current() == agent:buffer() ]], true, "the blocked agent is visited")
t.lua [[ agent:send_keys("1") ]]
reach "done"

t.settle()
local wakeups = t.wakeups()
t.advance(10000)
t.settle()
t.eq(t.wakeups(), wakeups, "wake-ups in 10 s with an idle agent")

t.lua [[ agent:kill() ]]
reach(nil)
t.eq(t.lua [[ return #ned.agents.list() ]], 0)

local rows = t.script("seq 1 600; echo complete; read answer", "1..600; echo complete; [Console]::ReadLine()")
t.lua(([[
  ned.spawn(function()
    agent = ned.agents.start { kind = "claude", argv = %s, cwd = %q, placement = "hidden", wait = false }
  end)
]]):format(t.source(rows), t.tmp()))
t.settle()
t.ok(t.term.wait_screen(t.lua "return agent:buffer().name", "complete", 10000))
for _, source in ipairs { "recent", "recent-unwrapped" } do
  t.lua(([[ recent = nil; ned.spawn(function() recent = agent:read { source = %q, lines = 550 } end) ]]):format(source))
  t.settle()
  local text = t.lua "return recent"
  t.ok(text:find("100\n101\n", 1, true) and text:find("600\ncomplete", 1, true), source)
end
t.lua [[ agent:kill() ]]
