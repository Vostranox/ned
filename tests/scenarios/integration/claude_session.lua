-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: api, git, term, proc

-- Claude Code hooks checkpoint a turn and route its proposed change through the IDE server.

local t = ned.test
t.scheme "ned-adv360"
if t.term.engine() ~= "ghostty" then
  print("integration/claude_session: this build has no terminal engine")
  return
end
local server = t.api.start()
t.ok(server.cli, "the thin client exists (cargo build -p ned)")
-- The IDE server publishes its lockfile and port at startup.idle.
t.api.startup_idle()
local dir = t.git.fixture("demo")
local readme = dir .. "/README.md"

local function read(path)
  local f = assert(io.open(path))
  local s = f:read("a")
  f:close()
  return s
end

local function wait_for(ready, what)
  for _ = 1, 1000 do
    t.settle()
    local got = ready()
    if got then
      return got
    end
    t.proc.run("sleep", "0.02")
  end
  error(("timed out waiting for %s\n%s"):format(what, t.buffer("Messages") or ""))
end

t.lua(([[
  ned.env.set("NED_CLI", %q)
  ned.env.set("NED_IDE_LOCKS", ned.dirs.data .. "/claude/ide")
]]):format(server.cli))
local fake = t.root() .. "/tests/data/agents/claude"
t.lua(([[
  ned.spawn(function()
    _G.agent = ned.agents.start { kind = "claude", argv = { "python3", "-I", %q }, cwd = %q,
                                  placement = "hidden", wait = false }
  end)
]]):format(fake, dir))
t.settle()
local name = t.lua [[ return agent:buffer().name ]]
t.ok(t.term.wait_screen(name, "? for shortcuts", 10000), "the stand-in draws its prompt box")

-- The stand-in draws no input until Enter. Wait for the detector to recognise
-- its idle prompt so the send cannot race the startup echo check.
t.lua [[
  ned.spawn(function()
    agent:wait { until_state = "idle" }
    agent:prompt("diff README.md")
  end)
]]
local review = wait_for(function()
  return t.lua [[
    for _, b in ipairs(ned.buffer.list()) do
      if b.name:find("proposal: README.md", 1, true) == 1 then return b.name end
    end
  ]]
end, "the proposal")
t.eq(read(readme):find("// from claude", 1, true), nil, "nothing is written before the review")
t.lua(([[
  local b = ned.buffer.get(%q)
  for _, v in ipairs(ned.view.list()) do
    if v.buffer == b then v:select() return end
  end
  ned.view.current():set_buffer(b)
]]):format(review))
t.keys "S"
t.keys "C-c C-c"
t.ok(t.term.wait_screen(name, "openDiff: FILE_SAVED", 20000), "Claude hears that the diff was kept")
t.ok(read(readme):find("// from claude\n", 1, true), "and writes the file: " .. read(readme))

local listed = t.api.wait_process(t.api.spawn({ server.cli, "checkpoint", "list" }, { dir = dir, as = "terminal" }), 20000)
t.eq(listed.code, 0, listed.stderr)
t.ok(listed.stdout:find('"label":"diff README.md"', 1, true), listed.stdout)

local function state()
  return t.lua [[ return agent:state() ]]
end
for _ = 1, 400 do
  if state() == "done" then
    break
  end
  t.advance(250)
  t.term.wait_screen(name, "never shown", 20)
end
t.eq(state(), "done", "a turn that ended unseen")
t.keys "M-x agents.next_attention RET"
t.eq(t.lua [[ return ned.buffer.current() == agent:buffer() ]], true, "the attention key visits it")
t.eq(state(), "done", "the visited result stays on its row")

t.lua [[ ned.spawn(function() agent:prompt("exit") end) ]]
t.settle()
