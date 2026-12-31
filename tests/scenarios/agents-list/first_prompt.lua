-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: term

-- The mock drops input until its composer appears. Only Enter outside a paste submits a turn.
local t = ned.test
t.scheme "ned-adv360"
if t.term.engine() ~= "ghostty" then return end
local mock = t.root() .. "/tests/scenarios/agents-list/mock-agent"
local notes = t.file("proj/sub/notes.txt", 'fn café() { "quoted" }\nreturn naïve\n')
t.file("proj/.project", "")

local function contents(path)
  local file = assert(io.open(path))
  local text = file:read("a")
  file:close()
  return text
end

-- Keep the manual clock in step with the child while the startup gate polls the screen.
local function wait(done, what)
  for _ = 1, 400 do
    if done() then return end
    t.advance(100)
    t.proc.run("sleep", "0.1")
  end
  error("never " .. what .. "\n" .. t.screen())
end

local function use(cli, startup, wait_for)
  local log = t.file(cli .. ".log", "")
  local argv = t.stand_in(mock, cli, "--log", log, "--startup", startup)
  if wait_for then
    table.insert(argv, "--wait-for")
    table.insert(argv, wait_for)
  end
  local program = t.command_line(argv)
  t.lua(([[
    ned.opt.agents.choose = false
    ned.opt.agents.default = %q
    ned.opt.agents.program = %q
  ]]):format(cli, program))
  t.open(notes)
  t.lua [[ ned.window.current():set_selections({ 0 }) ]]
  return log
end

local function focused()
  t.ok(t.lua [[
    agent = ned.agents.current()
    return agent and agent:buffer() == ned.buffer.current()
  ]], "the new agent has focus\n" .. t.screen())
  return t.lua [[ return agent:id() ]]
end

local function shows(text)
  wait(function()
    local name = t.lua [[ return agent:name() ]]
    return t.term.screen(name):find(text, 1, true)
  end, "saw " .. text)
end

local function stop()
  t.keys "M-m SPC z l y"
  wait(function() return t.lua [[ return agent:buffer() == nil ]] end, "stopped")
end

local function expect_prompt(log, expected)
  wait(function() return contents(log) ~= "" end, "received the question")
  local got = contents(log)
  local escaped = expected:gsub("\\", "\\\\"):gsub("\n", "\\n"):gsub('"', '\\"')
  t.eq(got:match('^{"cli": "%w+", "via": "typed", "text": "(.*)"}%s*$'), escaped, got)
end

local function submitted(log, expected)
  expect_prompt(log, expected)
  stop()
end

local function ask(log, context)
  t.eq(contents(log), "", "no early input or automatic submission")
  t.type "explain"
  t.keys "RET"
  submitted(log, context .. "explain")
end

local go = t.file("release", "")
assert(os.remove(go))
local log = use("claude", "0.2", go)
t.keys "k k"
t.record_screens()
t.keys "SPC z f"
focused()
t.expect_echo_match("@notes%.txt#L1%-2, waiting for the agent to start$")
shows("Starting claude")
t.file("release", "")
shows("@notes.txt#L1-2")
local frames = table.concat(t.screens(), "\n")
t.ok(not frames:find("Prompt for", 1, true), frames)
ask(log, "@notes.txt#L1-2 ")

assert(os.remove(go))
log = use("codex", "0.2", go)
t.keys "k SPC z f"
focused()
t.type "explain"
t.keys "RET"
shows("Starting codex")
t.file("release", "")
submitted(log, "@notes.txt (line 1) explain")

assert(os.remove(go))
log = use("codex", "0.2", go)
t.keys "k SPC z f"
focused()
shows("Starting codex")
t.type "still writing"
t.keys "RET M-m SPC z c"
t.lua [[ ned.kill.new("keep this") ]]
t.keys "M-m SPC z u M-x live.copy_output RET"
wait(function() return (t.echo() or ""):find("has no reply to copy", 1, true) end, "refused to copy input")
t.eq(t.lua [[ return (ned.kill.get()) ]], "keep this")
t.keys "q"
t.file("release", "")
shows("still writing")
t.eq(contents(log), "", "cancelling left the question in the input without its Enter")
t.ok(not t.term.screen(t.lua [[ return agent:name() ]]):find("@notes.txt", 1, true), "the context was taken back")
stop()

assert(os.remove(go))
log = use("codex", "0.2", go)
t.keys "k SPC z f"
focused()
shows("Starting codex")
t.lua [[ agent:report { state = "blocked", reason = "permission" } ]]
t.advance(31000)
t.type "y"
wait(function() return contents(log):find('"text": "y"', 1, true) end, "answered during startup")
stop()
t.file("release", "")

assert(os.remove(go))
log = use("codex", "0.2", go)
t.keys "k SPC z f"
local slow = focused()
shows("Starting codex")
t.advance(31000)
t.settle()
t.expect_echo_match("context was not sent")
t.file("release", "")
shows("Ready.")
t.keys "M-m SPC z b"
t.ok(t.lua [[ return ned.window.current():selections()[1].mark ~= nil ]])
t.keys "SPC z e"
t.eq(focused(), slow)
shows("@notes.txt (line 1)")
ask(log, "@notes.txt (line 1) ")

for i, answer in ipairs { "M-y", "n", "C-g" } do
  log = use("codex", "0.2")
  local project = "trust" .. i
  t.file(project .. "/.project", "")
  t.file(project .. "/.ned/project.toml", '[env]\nLEVEL = "trusted"\n')
  t.open(t.file(project .. "/input.txt", "select me\n"))
  wait(function() return t.screen():find("Trust .ned/project.toml", 1, true) end, "first trust question")
  t.keys "C-g"
  t.record_screens()
  t.keys "k SPC z f"
  wait(function() return t.screen():find("trust?", 1, true) end, "agent trust question")
  t.advance(31000)
  t.eq(t.lua [[ return #ned.terminal.list() ]], 0)
  t.keys(answer)
  if answer == "C-g" then
    t.settle()
    t.eq(t.lua [[ return #ned.agents.list() ]], 0)
    t.eq(contents(log), "")
  else
    wait(function() return t.lua [[ return #ned.terminal.list() ]] == 1 end, "started after trust")
    focused()
    shows("@input.txt (line 1)")
    t.ok(not table.concat(t.screens(), "\n"):find("context was not sent", 1, true))
    ask(log, "@input.txt (line 1) ")
  end
end

local function kill_mock()
  t.lua [[ agent:kill() ]]
  wait(function() return t.lua [[ return agent:buffer() == nil ]] end, "stopped")
end

for _, scheme in ipairs { "emacs", "ned-adv360" } do
  t.scheme(scheme)
  local adv = scheme == "ned-adv360"
  local start_here = adv and "SPC z f" or "M-m a h"
  local compose = adv and "M-m SPC z a" or "M-m a q"

  -- A save by another program during startup can move the selected lines.
  assert(os.remove(go))
  log = use("codex", "0.2", go)
  local name = "shift-" .. scheme .. ".txt"
  t.open(t.file("proj/sub/" .. name, "one\ntwo\nthree\n"))
  t.lua [[ ned.window.current():set_selections({{ mark = 4, head = 8 }}, { region = "active" }) ]]
  t.keys(start_here)
  focused()
  shows("Starting codex")
  t.file("proj/sub/" .. name, "header\none\ntwo\nthree\n")
  t.file("release", "")
  local header = "From " .. name .. ":2:"
  shows(header)
  t.type "explain"
  t.keys "RET"
  expect_prompt(log, header .. "\n```\ntwo\n```\nexplain")
  kill_mock()

  log = use("opencode", "0.2")
  t.keys(start_here)
  focused()
  wait(function() return t.lua [[ return agent:state() ]] == "idle" end, "ready")
  t.type "private"
  shows("┃ private")
  t.keys(compose)
  t.type "separate"
  t.keys "C-c C-c"
  wait(function() return (t.echo() or ""):find("has unsent text in its input", 1, true) end, "protected the draft")
  t.eq(contents(log), "")
  t.eq(t.lua [[ return ned.buffer.current():text() ]], "separate")
  t.keys "C-c C-k"
  kill_mock()

  -- An erased draft must be recognized before ned's own context fills the input.
  log = use("codex", "0.2")
  t.keys(start_here)
  focused()
  wait(function() return t.lua [[ return agent:state() ]] == "idle" end, "ready")
  t.type "x"
  shows("› x")
  t.keys "<backspace>"
  -- A cleared screen during a redraw doesn't yet show an empty input.
  shows("\n›\n")
  t.keys(adv and "M-m SPC z b" or "M-m l b")
  t.keys(adv and "SPC z e" or "M-m a s")
  shows("@notes.txt")
  t.keys(compose)
  t.type "explain"
  t.keys "C-c C-c"
  expect_prompt(log, "@notes.txt explain")
  kill_mock()
end

log = use("codex", "0.3")
t.lua [[
  editor = ned.window.current()
  ned.opt.agents.choose = true
  ned.opt.agents.placement = "popup"
]]
t.keys "k k SPC z h"
t.settle()
t.ok(t.screen():find("Agent %("), t.screen())
t.keys "RET"
focused()
t.ok(t.lua [[ return ned.window.current() ~= editor and editor.buffer.name == "notes.txt" ]], "popup")
t.lua [[ ned.opt.agents.placement = "window" ]]
shows("@sub/notes.txt (lines 1-2)")
ask(log, "@sub/notes.txt (lines 1-2) ")

for _, selected in ipairs { false, true } do
  log = use("opencode", "0.3")
  if selected then
    t.config [[ ned.opt.agents.new_sends_region = false ]]
    t.keys "k"
  end
  t.keys "SPC z f"
  focused()
  wait(function() return t.lua [[ return agent:state() ]] == "idle" end, "ready")
  ask(log, "")
end

log = use("codex", "0.3")
t.keys "SPC z e"
focused()
shows("@notes.txt")
ask(log, "@notes.txt ")

log = use("codex", "0.2")
t.lua [[
  sender = ned.window.current()
  ned.opt.agents.choose = true
]]
t.keys "k SPC z e"
t.settle()
t.ok(t.screen():find("Agent %("), t.screen())
t.lua [[ sender:set_selections({ 0 }) ]]
t.keys "RET"
t.settle()
t.expect_messages "The source buffer changed while choosing the agent"
t.eq(t.lua [[ return #ned.agents.list() ]], 0)
t.eq(contents(log), "")

t.open(t.file("proj/sub/mapped.txt", "before\nonly this\nprivate\n"))
t.lua [[
  sender = ned.window.current()
  sender:set_selections({{ mark = 7, head = 16 }}, { region = "active" })
]]
t.keys "SPC z e"
t.settle()
t.ok(t.screen():find("Agent %("), t.screen())
t.lua [[ sender.buffer:insert(0, "more output\n") ]]
t.keys "RET"
focused()
shows("only this")
ask(log, "From mapped.txt:3 (unsaved):\n```\nonly this\n```\n")
