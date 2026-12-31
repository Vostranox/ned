-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: api, term

-- The agent API and CLI enforce permissions per session, even across renames.

local t = ned.test
t.area_keys()
if t.term.engine() ~= "ghostty" then
  print("agents/api: this build has no terminal engine")
  return
end
local fake = t.root() .. "/tests/data/agents/claude"
local server = t.api.start()
local user = t.api.client()
t.lua(([[
  _G.states = {}
  ned.on("agent.state_changed", function(ev) table.insert(states, ev.args[1].state) end)
  ned.spawn(function()
    _G.agent = ned.agents.start { kind = "claude", argv = %s, cwd = %q,
                                  placement = "hidden", wait = false }
  end)
]]):format(t.source(t.stand_in(fake)), t.tmp()))

-- The terminal draws in real time. Keep detection's clock in step with it during startup and
-- the turn. Settling would jump to the next timer, possibly past the prompt's 5 s deadline.
local function wait_for_agent(pending, limit_ms)
  for _ = 1, limit_ms / 20 do
    t.advance(20)
    local done, got = pcall(t.api.wait, pending, 20)
    if done then
      return got
    end
  end
end

local id = t.lua [[ return agent:id() ]]
local ready = t.api.send(user, "agent.wait", { session = id, ["until"] = { "idle" } })
local idle = wait_for_agent(ready, 10000)
local screen = t.term.screen(t.lua [[ return agent:buffer().name ]])
t.ok(screen:find("? for shortcuts", 1, true), "the agent draws its prompt box\n" .. screen)
t.ok(idle and idle.result and idle.result.state == "idle", "the agent is idle")

local function cli(...)
  local run = t.api.wait_process(t.api.spawn({ server.cli, "agent", ... }, { as = "terminal" }), 20000)
  t.eq(run.code, 0, "ned agent " .. table.concat({ ... }, " ") .. ": " .. tostring(run.stderr))
  return run.stdout
end
local listed = cli("list")
t.ok(listed:find('"name":"tmp/claude"', 1, true), "listed by its name: " .. listed)
t.ok(cli("wait", "tmp/claude", "--until", "idle"):find('"state":"idle"', 1, true), "already idle")
t.ok(cli("read", "tmp/claude", "--source", "detection", "--text"):find("? for shortcuts", 1, true))
t.ok(cli("explain", "tmp/claude"):find('"visible_idle":true', 1, true), "the prompt box is in sight")

local pending = t.api.send(user, "agent.prompt", { session = "tmp/claude", text = "hello", wait = true })
t.eq(t.api.poll(pending), nil, "Enter waits 300 ms")
t.advance(300)
local answer = wait_for_agent(pending, 20000)
t.ok(answer and answer.result, "the prompt was answered: " .. tostring(answer and answer.error and answer.error.message))
t.eq(answer.result.state, "done", "the turn ended, unseen")
t.ok(t.lua [[ return table.concat(states, " ") ]]:find("working done", 1, true), "the changes were announced")

local agent = t.api.client { class = "agent" }
t.eq(t.api.call(agent, "agent.get", { session = "tmp/claude" }).state, "done", "an agent reads freely")
local asked = t.api.send(agent, "agent.prompt", { session = "tmp/claude", text = "more" })
t.ok(t.api.wait_screen("agent.prompt tmp/claude", 5000), "driving another's session asks the user")
t.keys "M-x notify.act RET deny RET"
t.eq(t.api.wait(asked).error.kind, "permission_denied")

local own = t.api.client { class = "agent", session = id }
t.eq(t.api.call(own, "agent.report", { state = "working", reason = "a tool" }).state, "working",
  "an agent reports its own state")
local linked = t.api.call(own, "agent.report_session", { native_id = "n-1", cwd = t.tmp() })
t.eq(linked.native_id, "n-1", "and its own session id")
t.eq(table.concat(linked.resume, " "), "claude --resume n-1")
t.eq(t.api.try(own, "agent.report_session", { native_id = "--continue" }).error.kind, "invalid_argument",
  "an option is no session id")
t.eq(table.concat(t.api.call(own, "agent.get", { session = linked.session }).resume, " "), "claude --resume n-1")
t.ok(t.api.call(own, "agent.release", {}).state ~= "working", "released, the screen decides again")
t.eq(t.api.try(agent, "agent.report", { session = "tmp/claude", state = "idle" }).error.kind,
  "permission_denied", "an agent reports about no other session")

t.lua(([[
  ned.spawn(function()
    _G.twin = ned.agents.start { kind = "claude", argv = { "sleep", "600" }, cwd = %q, placement = "hidden",
                                 wait = false }
  end)
]]):format(t.tmp()))
t.settle()
t.eq(t.api.call(user, "agent.get", {session = "tmp/claude<2>"}).session, t.lua [[return twin:id()]])
t.eq(t.api.try(user, "agent.get", {session = "claude:tmp"}).result, nil, "old spellings are unknown")
t.ok(cli("rename", "tmp/claude", "first"):find('"name":"first"', 1, true))
t.eq(t.api.call(user, "agent.get", {session = "first"}).session, t.lua [[return agent:id()]])
t.eq(t.lua [[return twin:name()]], "tmp/claude<2>")
local pending_rename = t.api.send(agent, "agent.rename", { session = "first", name = "approved" })
t.ok(t.api.wait_screen("agent.rename first", 5000))
t.lua [[ agent:rename("moved") twin:rename("first") ]]
t.keys "M-x notify.act RET allow RET"
t.eq(t.api.wait(pending_rename).result.session, t.lua [[ return agent:id() ]])
t.eq(t.lua [[ return twin:name() ]], "first")
t.lua [[ twin:kill() ]]
t.lua [[ agent:kill() ]]
