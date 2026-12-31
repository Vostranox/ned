-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: term

-- An agent stopped while project trust is pending stays stopped after either answer.

local t = ned.test
t.area_keys()
if t.term.engine() ~= "ghostty" then
  print("agents/start_untrusted: this build has no terminal engine")
  return
end

local function wait_for(ready, what)
  for _ = 1, 200 do
    if ready() then
      return
    end
    t.advance(10)
  end
  error("timed out waiting for " .. what .. "\n" .. t.screen())
end

t.file("engine/.project", "")
t.file("engine/.ned/project.toml", '[env]\nLEVEL = "14"\n')
local input = t.file("engine/input.txt", "")
t.open(input)
wait_for(function() return t.screen():find("Trust .ned/project.toml", 1, true) end, "the project's question")
t.keys "C-g"

t.lua(([[
  ned.spawn(function()
    local _, err = pcall(ned.agents.start, { kind = "claude", argv = { "sleep", "600" }, cwd = %q,
                                             placement = "hidden", timeout_ms = 500 })
    failed = { kind = err.kind, session = err.data and err.data.session }
  end)
]]):format(input:match("^(.*)[/\\]")))
wait_for(function() return t.screen():find("trust?", 1, true) end, "the question before the agent starts")
wait_for(function() return t.lua [[ return failed ~= nil ]] end, "the timeout")
t.eq(t.lua [[ return failed.kind ]], "timeout")
t.eq(t.lua [[ return #ned.terminal.list() ]], 0, "no program runs yet")

t.lua [[
  local agent = ned.agents.get(failed.session)
  ned.spawn(function()
    local ok, err = pcall(agent.prompt, agent, "queued", { timeout_ms = 1000 })
    timed = not ok and err.kind
  end)
  waiting = ned.spawn(function()
    local ok, err = pcall(agent.wait, agent, { until_state = "working" })
    wait_kind = not ok and err.kind
  end)
  sending = ned.spawn(function()
    local ok, err = pcall(agent.prompt, agent, "discard")
    send_kind = not ok and err.kind
  end)
]]
wait_for(function() return t.lua [[ return timed ~= nil ]] end, "the prompt deadline")
t.eq(t.lua [[ return timed ]], "timeout")
t.lua [[ waiting:cancel() sending:cancel() ]]
t.advance(10)
t.eq(t.lua [[ return wait_kind ]], "cancelled")
t.eq(t.lua [[ return send_kind ]], "cancelled")
t.lua [[ ned.agents.get(failed.session):kill() ]]
t.settle()
t.eq(t.lua [[ return #ned.agents.list() ]], 0, "the agent is gone")

t.keys "M-y"
t.advance(1000)
t.ok(not t.screen():find("trust?", 1, true), t.screen())
t.eq(t.lua [[ return #ned.agents.list() ]], 0, "the answer starts no agent")
t.eq(t.lua [[ return #ned.terminal.list() ]], 0, "nor its program")
