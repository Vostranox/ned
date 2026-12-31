-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: api, proc, term

-- Only the visible conversation should reconnect while the session comes back.
local t = ned.test
t.scheme "ned-adv360"
t.resize(140, 36)
local server = t.api.start()
local program = t.exe(server.cli:match("^(.*)/[^/]+$") .. "/ned-test-acp")
t.lua(([[
  ned.opt.agents.default = "codex"
  ned.opt.agents.use_acp = { "codex" }
  ned.opt.agents.choose = false
  ned.opt.agents.acp_adapters = {
    codex = { command = %q, args = { "--scenario", "dotted-id" }, label = "Codex" }
  }
  ned.opt.session.resume_agents = true
  ned.opt.prompt.inline_reveal = "always"
]]):format(program))

local function wait_for(ready, what)
  for _ = 1, 500 do
    t.settle()
    if ready() then return end
    t.advance(20)
    t.proc.run("sleep", "0.02")
  end
  error(("timed out waiting for %s\n%s\n%s"):format(what, t.screen(), t.buffer("Messages") or ""))
end

local function ready(name, replay)
  wait_for(function()
    local state = t.lua(([[ local a = ned.agents.get(%q); return a and a:state() ]]):format(name))
    return state == "idle" and (not replay or t.buffer(name):find("I will look", 1, true))
  end, name)
end

local function start(dir)
  t.file(dir .. "/.project", "")
  t.open(t.file(dir .. "/" .. dir .. ".txt", "source\n"))
  t.keys "M-x agents.new_here RET"
  t.ok(t.api.wait_screen("Let Codex and other ACP agents", 10000), t.screen())
  t.advance(500)
  t.keys "M-y"
  ready(dir .. "/codex")
end

start("hidden")
t.type "keep this draft"
-- Each adapter starts numbering at one. Give the two conversations distinct session IDs.
t.lua [[
  local adapters = ned.opt.agents.acp_adapters
  adapters.codex.args = { "--scenario", "load-replay" }
  ned.opt.agents.acp_adapters = adapters
]]
start("shown")
local cmd = t.script("echo ready", "echo ready")
t.lua(([[ shell = ned.terminal.open { name = "quiet-shell", placement = "hidden", cmd = %s } ]])
  :format(t.source(cmd)))
t.ok(t.term.wait_exit("quiet-shell", 10000))
t.eq(t.lua [[ return ned.buffer.current().name ]], "shown/codex")
t.keys "M-x session.save RET"
t.expect_echo "Session saved"

-- Closing the originals updates the current recording. Use the snapshot from before they closed.
t.lua [[
  ned.window.current():set_buffer(ned.buffer.get("shown.txt"))
  shell:kill()
]]
for _, name in ipairs({ "hidden/codex", "shown/codex" }) do
  t.lua(([[ ned.spawn(function() ned.buffer.get(%q):kill() end) ]]):format(name))
  t.ok(t.api.wait_screen("Kill agent " .. name, 10000), t.screen())
  t.keys "y"
  wait_for(function() return not t.buffer(name) end, name .. " to close")
end
t.keys "M-x session.restore_snapshot RET"
t.ok(t.api.wait_screen("Restore snapshot", 10000), t.screen())
t.keys "RET"
ready("shown/codex", true)

local function still_hidden()
  t.eq(t.lua [[ return #ned.agents.list() ]], 1)
  t.eq(t.lua [[ return #ned.terminal.list() ]], 0)
  t.ok(t.buffer("hidden/codex"):find("This agent buffer", 1, true))
  t.ok(t.buffer("quiet-shell"):find("This terminal buffer", 1, true))
end

still_hidden()
local function choose(name)
  local text = t.lua [[ return ned.buffer.current():text() ]]
  local at = assert(text:find(name, 1, true), text)
  t.lua(("ned.view.current():set_selections({ %d })"):format(at - 1))
  t.settle()
end

t.lua [[
  edit = ned.window.current()
  edit:set_buffer(ned.buffer.get("shown.txt"))
  ned.opt.live.follow = true
  ned.opt.picker.preview = "right"
]]
t.settle()
t.keys "M-x live.side_focus RET"
t.settle()
local live = t.buffer("Live")
for _, name in ipairs({ "hidden/codex", "shown/codex", "quiet-shell" }) do
  t.ok(live:find(name, 1, true), live)
end
-- Restoring the file when the preview ends must leave point on the saved agent.
choose("shown/codex")
t.eq(t.lua [[ return edit.buffer.name ]], "shown/codex")
choose("hidden/codex")
t.eq(t.lua [[ return edit.buffer.name ]], "shown.txt")
t.keys "l"
t.expect_echo "The agent is not connected"
still_hidden()
t.keys "/"
t.type "hidden idle"
t.keys "RET"
t.settle()
t.ok(t.buffer("Live"):find("hidden/codex", 1, true), t.buffer("Live"))
t.keys "1"
t.settle()
still_hidden()
t.keys "l"
t.expect_echo "The agent is not connected"
t.keys "K"
t.expect_echo "No finished entries in this list"
t.keys "k"
t.ok(t.api.wait_screen("Discard the draft in hidden/codex?", 10000), t.screen())
t.keys "n"
t.keys "M-x live.side RET"
t.settle()

local function browse(command, name, kind)
  t.keys("M-x " .. command .. " RET")
  t.type(name)
  t.settle()
  t.eq(t.lua [[ return ned.picker.session().current ]], name)
  still_hidden()
  t.keys "M-a"
  t.settle()
  t.lua [[ ned.view.current():set_selections({ 0 }) ]]
  t.keys ","
  t.expect_echo("This " .. kind .. " buffer comes back from the session when a window shows it.")
  t.settle()
  still_hidden()
  t.keys "q"
  t.settle()
end
browse("live.switch", "quiet-shell", "terminal")
browse("agents.switch", "hidden/codex", "agent")

t.scheme "emacs"
t.keys "M-x agents.list RET"
t.settle()
local agents = t.buffer("agents")
t.ok(agents:find("shown/codex", 1, true) and not agents:find("quiet-shell", 1, true), agents)
choose("hidden/codex")
for _, key in ipairs({ "r", "c", "z", "x" }) do
  t.keys(key)
  t.expect_echo "The agent is not connected"
end
still_hidden()
t.keys "RET"
ready("hidden/codex", true)
t.eq(t.lua [[ return ned.buffer.current().name ]], "hidden/codex")
t.eq(t.buffer("hidden/codex"):match("[^\n]*$"), "keep this draft")
t.eq(t.lua [[ return #ned.agents.list() ]], 2)
t.eq(t.lua [[ return #ned.terminal.list() ]], 0)

-- Explicitly stopping a restored agent retains its draft and directory, but removes the row.
t.lua [[ ned.spawn(function() ned.agents.get("hidden/codex"):kill() end) ]]
wait_for(function() return t.lua [[ return #ned.agents.list() ]] == 1 end, "hidden agent to stop")
t.eq(t.buffer("hidden/codex"):match("[^\n]*$"), "keep this draft")
t.keys "M-x checkpoint.create RET"
t.ok(t.api.wait_screen("Checkpoint label", 10000), t.screen())
t.keys "C-g"
t.keys "M-x agents.list RET"
t.settle()
t.ok(not t.buffer("agents"):find("hidden/codex", 1, true), t.buffer("agents"))
t.keys "q"
t.keys "M-x live.side_focus RET"
t.settle()
t.ok(not t.buffer("Live"):find("hidden/codex", 1, true), t.buffer("Live"))
