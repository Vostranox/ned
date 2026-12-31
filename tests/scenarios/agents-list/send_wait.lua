-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: api, term

-- Cancelling before the paste keeps the context back and the question as a draft.
-- A paste in flight can still land. Its held question stays unsubmitted.
local t = ned.test
t.scheme "ned-adv360"
if t.term.engine() ~= "ghostty" then return end
local mock = t.root() .. "/tests/scenarios/agents-list/mock-agent"
local notes = t.file("proj/sub/notes.txt", "one\ntwo\n")
t.file("proj/.project", "")
local go = t.file("release", "")
assert(os.remove(go))
-- Wide enough for the mode line to show the whole notice beside its spinner.
t.resize(200, 24)

-- Keep the manual clock in step with the child while the startup gate polls the screen.
local function wait(done, what)
  for _ = 1, 400 do
    if done() then return end
    t.advance(100)
    t.proc.run("sleep", "0.1")
  end
  error("never " .. what .. "\n" .. t.screen())
end

local function contents(path)
  local file = assert(io.open(path))
  local text = file:read("a")
  file:close()
  return text
end

local function mode_line()
  return t.screen():match("\n([^\n]*)\n[^\n]*\n?$") or ""
end

local function spins()
  return mode_line():find("\226[\160-\163].") ~= nil
end

local function send(keys, extra)
  local log = t.file("codex.log", "")
  local argv = t.stand_in(mock, "codex", "--log", log, "--startup", "0.2", "--wait-for", go)
  for _, arg in ipairs(extra or {}) do table.insert(argv, arg) end
  t.lua(([[
    ned.opt.agents.choose = false
    ned.opt.agents.default = "codex"
    ned.opt.agents.program = %q
  ]]):format(t.command_line(argv)))
  t.open(notes)
  t.lua [[ ned.window.current():set_selections({ 0 }) ]]
  if type(keys) == "function" then keys() else t.keys(keys) end
  t.ok(t.lua [[
    agent = ned.agents.current()
    return agent ~= nil
  ]], "the send started an agent\n" .. t.screen())
  return log
end

local function name() return t.lua [[ return agent:name() ]] end
local function agent_shows(text) return t.term.screen(name()):find(text, 1, true) end

local function ready()
  wait(function() return agent_shows "Ready." end, "saw the agent ready")
  for _ = 1, 10 do
    t.advance(100)
    t.proc.run("sleep", "0.05")
  end
end

local function stop()
  t.lua [[ agent:kill() ]]
  wait(function() return t.lua [[ return agent:buffer() == nil ]] end, "stopped")
  assert(os.remove(go))
end

local function named(what)
  t.expect_echo_match("waiting for the agent to start$")
  t.ok(not spins(), what .. ": nothing flashes at first\n" .. mode_line())
  t.advance(250)
  local key = (t.echo() or ""):match("waiting for the agent to start %((.-) to cancel%)$")
  t.ok(key, what .. ": the notice names the key\n" .. t.screen())
  t.ok(spins(), what .. ": the mode line's spinner\n" .. mode_line())
  return key
end

local function wait_ended(what)
  t.ok(not (t.echo() or ""):find("to cancel", 1, true), what .. ": the notice went: " .. tostring(t.echo()))
  t.ok(not spins(), what .. ": the spinner went\n" .. mode_line())
end

t.lua [[
  ned.opt.lsp.diagnostics = true
]]
t.open(notes)
t.lua [[
  ned.lsp.diagnostics.set(ned.buffer.current(), "lint", {
    { start = { line = 1, col = 0 }, ["end"] = { line = 1, col = 3 }, severity = "warning",
      message = "unused", code = "W1" },
  })
]]
t.settle()

for command, case in pairs {
  ["agents.send"] = { keys = "k SPC z e", context = "notes.txt (line 1)" },
  ["agents.send_diagnostics"] = { keys = "SPC z d", context = "unused" },
} do
  send(case.keys)
  t.eq(named(command), "ESC")
  t.file("release", "")
  wait(function() return agent_shows(case.context) end, "saw the context")
  wait(function() return not spins() end, "ended the wait")
  wait_ended(command)
  local _, pastes = t.term.screen(name()):gsub(case.context:gsub("%p", "%%%0"), "")
  t.eq(pastes, 1, t.term.screen(name()))
  stop()

  send(case.keys)
  t.ok(t.lua [[ return agent:buffer() == ned.buffer.current() ]], t.screen())
  t.keys(named(command))
  t.expect_echo "Cancelled"
  wait_ended(command)
  t.file("release", "")
  ready()
  t.ok(not agent_shows(case.context), command .. ": the context stayed back\n" .. t.term.screen(name()))
  stop()
end

-- The pending composer and its context share the same startup cancellation.
for _, terminal in ipairs { true, false } do
  t.scheme(terminal and "ned-adv360" or "emacs")
  local log = send(terminal and "k SPC z e" or "C-SPC C-n M-m a s")
  local cancel = named("agents.send")
  t.lua [[ recipient = ned.window.current() ]]
  t.keys "M-x agents.ask RET"
  t.type "keep this draft"
  t.lua [[ composer = ned.window.current() ]]
  t.keys "C-c C-c"
  t.advance(250)
  if terminal then t.lua [[ recipient:select() ]] end
  t.keys(cancel)
  t.expect_echo "Cancelled"
  t.file("release", "")
  ready()
  t.eq(contents(log), "")
  t.ok(not agent_shows "notes.txt", t.term.screen(name()))
  t.lua [[ composer:select() ]]
  t.eq(t.lua [[ return ned.buffer.current():text() ]], "keep this draft")
  t.keys "C-c C-k"
  stop()
end
t.scheme "ned-adv360"

local log = send("k SPC z e")
t.advance(250)
t.type "explain"
t.keys "RET ESC"
t.expect_echo "Cancelled"
t.lua [[ ned.spawn(function() agent:prompt("go on") end) ]]
t.advance(50)
t.type " this"
t.keys "RET"
t.file("release", "")
ready()
wait(function() return select(2, contents(log):gsub('"via": "typed"', "")) == 2 end, "took both\n" .. contents(log))
t.ok(contents(log):find('"text": "go on"}.*"text": "explain this"}'), contents(log))
t.ok(not contents(log):find("notes", 1, true), contents(log))
stop()

log = send("k SPC z e")
t.advance(250)
t.type "explain"
t.keys "RET ESC"
t.file("release", "")
ready()
t.eq(contents(log):find('"via": "typed"', 1, true), nil, contents(log))
stop()

for _, keys in ipairs {
  { scheme = "emacs", send = "C-SPC C-n M-m a s", cancel = "M-m a c" },
  { scheme = "ned-adv360", send = "k SPC z e", cancel = "M-m SPC z c" },
  { scheme = "ned-adv360", send = "k SPC z e", cancel = "ESC" },
} do
  t.scheme(keys.scheme)
  log = send(keys.send, { "--drop", "1" })
  t.advance(250)
  t.type "keep my question"
  t.keys "RET"
  t.file("release", "")
  wait(function() return contents(log):find('"via": "dropped", "text": "@notes', 1, true) end, "dropped the paste")
  t.keys(keys.cancel)
  if keys.cancel == "ESC" then wait_ended "after the first write" end
  wait(function() return agent_shows "@notes.txt (line 1) keep my question" end, "saw the paste and draft")
  t.eq(contents(log):find('"via": "typed"', 1, true), nil, contents(log))
  stop()
end

-- A background task has its own invocation to cancel.
send(function()
  t.lua [[ sending_task = ned.spawn(function() ned.command.run("agents.send") end) ]]
end)
t.advance(250)
t.ok(mode_line():find "to cancel", mode_line())
t.lua [[ sending_task:cancel() ]]
t.advance(2500)
t.ok(not spins(), "the send ended with the task\n" .. mode_line())
t.file("release", "")
ready()
t.ok(not agent_shows "notes.txt", "the context stayed back\n" .. t.term.screen(name()))
stop()

t.api.start()
local client = t.api.client()
for _, cancels in ipairs { false, true } do
  local pending
  send(function()
    pending = t.api.send(client, "command.run", { name = "agents.send" })
    wait(function() return t.lua [[ return ned.agents.current() ~= nil ]] end, "saw the call start the agent")
  end)
  t.advance(250)
  t.ok(spins(), "the call waits\n" .. mode_line())
  t.eq(t.api.poll(pending), nil)
  if cancels then
    t.api.cancel(pending)
    t.eq(t.api.wait(pending, 10000).error.kind, "cancelled")
    t.ok(mode_line():find "to cancel", "the notice stays with its key\n" .. mode_line())
  end
  t.file("release", "")
  ready()
  wait(function() return agent_shows "notes.txt" end, "saw the context land")
  wait(function() return not spins() end, "ended the notice")
  if not cancels then t.eq(t.api.wait(pending, 10000).error, nil) end
  stop()
end
