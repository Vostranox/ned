-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git, term, proc

-- Claude sessions resume in their original directories, including after a session restore.

local t = ned.test
t.scheme "ned-adv360"
t.lua [[ ned.opt.agents.use_acp = {} ]] -- Only the stand-in terminal agent runs in this scenario.
if t.term.engine() ~= "ghostty" then
  print("agents/resume: this build has no terminal engine")
  return
end
local root = t.root()
local program = root .. "/tests/scenarios/agents/agent"
local proj = t.file("work/app/main.rs", "fn main() {}\n"):match("^(.*)/main%.rs$")
local id = "3f2a9c1e-0b7d-4e55-9a10-6c2d8e4f1a77"
local other = t.file("work/other/README", "x\n"):match("^(.*)/README$")

local data = t.lua [[ return ned.dirs.data ]]
local projects = data .. "/claude/projects/-work-app"
t.proc.run("mkdir", "-p", projects)
local transcript = assert(io.open(projects .. "/" .. id .. ".jsonl", "w"))
transcript:write('{"type":"summary","summary":"Login fix","leafUuid":"x"}\n')
transcript:write(('{"type":"user","cwd":%q,"sessionId":%q,"message":{"role":"user","content":"fix the login bug"}}\n')
  :format(proj, id))
transcript:close()

local log = t.file("claude-cli.log", "")
local cli
if t.windows then
  -- Windows needs a batch file. Lua reads its CRLF as LF in text mode.
  cli = t.file("bin/claude-cli.cmd", ('@echo started %%*>> "%s"\r\n@%s\r\n')
    :format(log, t.command_line(t.stand_in(program, t.file("agent.log", "")))))
else
  cli = t.file("bin/claude-cli", ("#!/bin/sh\necho \"started $*\" >> %q\nexec python3 -I %q %q\n")
    :format(log, program, t.file("agent.log", "")))
  t.proc.run("chmod", "+x", cli)
end
t.lua(("ned.opt.agents.executables = { claude = %q }"):format(cli))
t.eq(t.lua [[ return ned.opt.agents.executables.claude ]], cli, "the stand-in, never the real CLI")

t.lua(([[
  ned.spawn(function()
    ned.agents.external { kind = "claude", native_id = "9b8c7d6e", project = %q }
  end)
]]):format(other))
t.settle()

t.keys "M-x agents.resume RET"
t.type "login"
t.keys "RET"

local function wait_for(ready, what)
  for _ = 1, 500 do
    t.settle()
    if ready() then return end
    t.proc.run("sleep", "0.02")
  end
  error("timed out waiting for " .. what .. "\n" .. t.screen() .. "\n" .. (t.buffer("Messages") or ""))
end

local function starts()
  local f = assert(io.open(log))
  local started = f:read("a")
  f:close()
  return started
end
wait_for(function() return starts() ~= "" end, "the first resume")
t.eq(starts(), "started --resume " .. id .. "\n", "the session resumed by agents.executables' program")
t.expect_echo "→ app/claude: resumed"
t.eq(t.lua [[ return ned.agents.list()[1].kind ]], "claude")

t.lua(([[
  ned.spawn(function()
    local resumed
    for _, s in ipairs(ned.agents.list()) do
      if s.surface == "terminal" then resumed = s end
    end
    ned.api.call("agent.report_session", { session = resumed.session, native_id = %q, cwd = %q })
  end)
]]):format(id, proj))
t.settle()
local saved = t.lua [[
  for _, b in ipairs(ned.session.capture().buffers) do
    if b.kind == "agent" then return b.data end
  end
]]
t.ok(saved, "the agents' recipe claims the terminal")
t.eq(table.concat(saved.argv, " "), "claude --resume " .. id)
t.eq(saved.cwd, proj)
t.eq(saved.program, "agent")

t.lua [[
  ned.opt.session.resume_agents = true
  active = ned.agents.get("app/claude")
  ned.window.current():set_buffer(active:buffer())
]]
t.keys "M-x session.save RET"
t.expect_echo "Session saved"
t.lua [[ active:rename("renamed") ]]
t.keys "M-x session.restore_snapshot RET"
t.settle()
t.keys "RET"
t.settle()
t.eq(t.lua [[ return ned.agents.get("app/claude"):id() ]], t.lua [[ return active:id() ]])
t.eq(t.lua [[ return #ned.agents.list() ]], 2, "one external and one running agent")

t.keys "M-x agents.resume RET"
t.type "outside ned"
t.keys "RET"
wait_for(function() return starts():find("9b8c7d6e", 1, true) end, "the second resume")
t.eq(starts(), "started --resume " .. id .. "\nstarted --resume 9b8c7d6e\n", "the session outside ned resumed")
t.lua [[
  ned.spawn(function()
    for _, s in ipairs(ned.agents.list()) do
      if s.surface == "terminal" then ned.agents.get(s.session):kill() end
    end
  end)
]]
t.ok(t.proc.wait_idle(10000), "the resumed processes ended")
wait_for(function() return t.lua [[ return #ned.terminal.list() == 0 ]] end, "the resumed terminals to close")

t.open(proj .. "/main.rs")
t.lua(([[
  ned.opt.session.resume_agents = true
  local function start()
    return ned.agents.start { kind = "claude", cwd = %q, project = %q, placement = "hidden", wait = false }
  end
  start_docs = start
  ned.spawn(function()
    docs = start()
    docs:rename("reader")
    ned.api.call("agent.report_session", { session = docs:id(), native_id = "docs-1", cwd = %q })
    ned.tab.new { name = "docs", buffer = docs:buffer() }
    ned.tab.select(1)
  end)
]]):format(proj, other .. "/docs", proj))
t.settle()
t.keys "M-x session.save RET"
t.expect_echo "Session saved"
t.lua [[
  ned.tab.close_others()
  docs:kill()
  ned.on("agent.detected", function(ev) detected_name = ev.data.name end)
  ned.on("buffer.renamed", function(ev)
    if ev.data.name:find("session: reader", 1, true) then temporary = true end
  end)
]]
t.ok(t.proc.wait_idle(10000), "the hidden agent's process ended")
-- The terminal's exit event can reach the core after the job left the process list.
wait_for(function() return t.buffer("reader") == nil end, "the old terminal to close before restore")
t.keys "M-x session.restore RET"
t.settle()
t.ok(t.buffer("reader"):find("This agent buffer", 1, true), t.buffer("reader"))
t.lua [[ ned.tab.select("docs") ]]
t.settle()
t.eq(t.lua [[ return detected_name ]], "reader")
t.eq(t.lua [[ return temporary ]], nil)
t.eq(t.lua [[ return ned.agents.get("reader"):info().project ]], other .. "/docs")

local again = t.lua [[
  for _, b in ipairs(ned.session.capture().buffers) do
    if b.name == "reader" then return b.kind .. ": " .. table.concat(b.data.argv or {}, " ") end
  end
]]
t.eq(again, "agent: claude --resume docs-1")
t.lua [[ ned.spawn(function() next_docs = start_docs():name() end) ]]
t.settle()
t.eq(t.lua [[ return next_docs ]], "docs/claude<2>")

-- The terminal starts in the project, but the prompt and the unfinished edit belong to its linked checkout.
local repo = t.git.fixture("demo", "clean"):gsub("\\", "/")
t.git.fixture_step(repo, "worktree", "add", "-q", "--detach", "../side")
local side = repo:match("^(.*)/") .. "/side"
t.lua(([[
  side = %q
  previous = ned.agents.external { kind = "claude", native_id = "turns", project = %q }
  ned.spawn(function()
    ned.checkpoint.create { session = previous, path = %q }
    ned.checkpoint.create { session = previous, path = side }
  end)
]]):format(side, repo, repo))
wait_for(function() return t.lua "return previous:info().checkpoints == 2" end, "both checkouts")

local function resume_turn()
  t.keys "M-x agents.resume RET"
  t.type "turns"
  t.keys "RET"
  wait_for(function()
    return t.lua [[
      terminal = ned.agents.of(ned.buffer.current())
      return terminal and terminal:info().native_id == "turns"
    ]]
  end, "the resumed terminal")
  t.lua [[
    ned.spawn(function()
      ned.api.call("agent.hook", { agent = "claude", event = "UserPromptSubmit",
        payload = { session_id = "turns", cwd = side, prompt = "linked turn" } })
    end)
  ]]
  wait_for(function() return t.lua "return terminal:info().checkpoints == 1" end, "the resumed capture")
end

local function review_line(line)
  t.keys "M-x agents.review RET"
  wait_for(function()
    local text = t.buffer("review: " .. t.lua("return terminal:name()"))
    return text and text:find(line, 1, true)
  end, line)
end

local accepted = t.file(side .. "/accepted.txt", "accepted text\n")
resume_turn()
review_line("+accepted text")
t.keys "M-x review.finish RET"
wait_for(function()
  return (t.buffer("Messages") or ""):find("Reviewed: checkpoint 2 taken", 1, true)
end, "the review to reuse the prompt checkpoint")
t.lua "terminal:kill()"
wait_for(function() return t.lua "return terminal:info() == nil" end, "the terminal to close")
resume_turn()
assert(os.remove(accepted))
review_line("-accepted text")
