-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Saved scrollback appears above the fresh shell without rerunning the command.
-- ext: proc, api

local t = ned.test
t.scheme "ned-adv360"
t.lua(t.windows and [[ ned.opt.terminal.shell = "cmd" ]] or [[ ned.env.set("SHELL", "/bin/sh") ]])
if t.term.engine() ~= "ghostty" then
  return
end
t.resize(200, 30)

local function wait_for(ready, what)
  for _ = 1, 500 do
    t.settle()
    if ready() then
      return
    end
    t.proc.run("sleep", "0.02")
  end
  error(("timed out waiting for %s\n%s"):format(what, t.buffer("Messages") or ""))
end

local dir = t.file("work/x.txt", "x\n"):match("^(.*)/x%.txt$")
local name = t.lua(([[
  local term = ned.terminal.open {
    cmd = { "sh", "-c", "echo HIST-$((40+2))" }, cwd = %q, name = "hist", placement = "hidden",
  }
  return term:buffer().name
]]):format(dir))
t.ok(t.term.wait_screen(name, "HIST-42", 10000), "the command printed its line")
t.ok(t.term.wait_exit(name, 10000), "an exited command can be killed without a prompt")

t.lua(([[ ned.window.current():set_buffer(ned.buffer.get(%q)) ]]):format(name))

local function saved()
  return t.lua(([[
    for _, b in ipairs(ned.session.capture().buffers) do
      if b.name == %q then return b.data.scrollback end
    end
  ]]):format(name))
end
t.eq(saved(), nil, "off: no history is kept")

local histories = t.lua "return ned.dirs.state" .. "/terminals"
t.lua [[ ned.opt.session.terminal_scrollback = true ]]
t.keys "M-x session.save RET"
wait_for(function() return t.echo() == "Session saved" end, "the saved session")
local file = histories .. "/" .. saved()
t.eq(t.proc.run("test", "-s", file).code, 0, "the acknowledged history is already on disk")
t.ok(t.proc.private(file), "only the user reads it")
if t.lua "return ned.os" ~= "windows" then
  t.eq(t.stat(file).mode, "600", "its mode")
end
t.ok(t.proc.run("cat", file).stdout:find("HIST-42", 1, true), "it holds the output")

t.lua(([[ ned.spawn(function() ned.buffer.get(%q):kill() end) ]]):format(name))
wait_for(function() return t.lua(("return ned.buffer.get(%q) == nil"):format(name)) end, "the original terminal to close")
t.keys "M-x session.restore_snapshot RET"
t.ok(t.api.wait_screen("Restore snapshot", 10000), t.screen())
t.keys "RET"
wait_for(function()
  return (t.buffer("Messages") or ""):find("Restored", 1, true) ~= nil
end, "the restore")
local suggestion = t.command_line { "sh", "-c", "echo HIST-$((40+2))" }
t.ok(t.term.wait_screen(name, suggestion, 30000),
  "the complete program is typed:\n" .. tostring(t.term.screen(name)) .. "\n" .. (t.buffer("Messages") or ""))

-- ConPTY's new prompt is on a fresh screen. Include scrollback to count both runs.
local function read_all()
  t.lua(([[ restored = nil; ned.spawn(function()
    restored = ned.terminal.of(ned.buffer.get(%q)):read { source = "all" }
  end) ]]):format(name))
  wait_for(function() return t.lua "return restored ~= nil" end, "the terminal history")
  return t.lua "return restored"
end
local function output_count(text)
  local count = 0
  for line in text:gmatch("[^\n]+") do
    if line == "HIST-42" then count = count + 1 end
  end
  return count
end
local text = read_all()
local history, typed = text:find("HIST-42\n", 1, true), text:find(suggestion, 1, true)
t.ok(history and typed and history < typed, ("the history shows above the fresh shell:\n%s"):format(text))
t.eq(output_count(text), 1, "only the saved command has run")

t.term.type((t.windows and "&" or ";") .. " SPC e c h o SPC r e s t o r e d RET")
t.ok(t.term.wait_screen(name, "\nHIST-42\nrestored\n", 10000),
  "the suggested command and the edit each printed their own line:\n" .. tostring(t.term.screen(name)))
t.eq(output_count(read_all()), 2, "the submitted command produced a fresh HIST-42 after the saved one")

local kept = saved()
t.ok(kept, "the restored terminal names its history")
assert(os.rename(histories, histories .. ".away"))
assert(io.open(histories, "wb")):close()
t.keys "M-x session.save RET"
wait_for(function() return (t.echo() or ""):find("Cannot save terminal history", 1, true) end, "the history error")
t.ok((t.echo() or ""):find("Session saved", 1, true), "the session is saved all the same: " .. (t.echo() or ""))
t.eq(saved(), kept, "the session keeps the last history written")
