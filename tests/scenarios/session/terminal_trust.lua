-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: proc, term

-- A saved command waits for the project trust decision and then for the user's Enter.
local t = ned.test
t.scheme "ned-adv360"
if t.term.engine() ~= "ghostty" then return end
t.proc.posix_shell()
if t.windows then
  -- ned knows a plain prompt only from the system's own `/bin/sh`; here bash marks its prompts.
  t.lua(("ned.opt.terminal.shell = %q"):format(t.command_line { t.git_bash(), "-i" }))
end
t.resize(160, 30)

local function wait_for(ready, what)
  for _ = 1, 500 do
    t.settle()
    if ready() then return end
    t.proc.run("sleep", "0.02")
  end
  error("timed out waiting for " .. what .. "\n" .. t.screen() .. "\n" .. (t.buffer("Messages") or ""))
end

local file = t.file("work/main.txt", "")
local dir = file:match("^(.*)/main%.txt$")
local name = t.lua(([[
  return ned.terminal.open {
    cmd = { "sh", "-c", "echo result-$((6*7)); echo main.txt:1:1: error: saved" }, cwd = %q, name = "saved", placement = "window",
  }:buffer().name
]]):format(dir))
t.ok(t.term.wait_exit(name, 10000), "the original command exited")
t.keys "M-x session.save RET"
t.expect_echo "Session saved"
t.lua(([[ ned.spawn(function() ned.buffer.get(%q):kill() end) ]]):format(name))
local function gone()
  return t.lua(("return ned.buffer.get(%q) == nil"):format(name))
end
wait_for(gone, "the original terminal to close")

t.file("work/.ned/project.toml", '[env]\nLEVEL = "trusted"\n')
t.open(file)
wait_for(function() return t.screen():find("Trust .ned/project.toml of work?", 1, true) end, "project trust")
t.keys "C-g"

local function restore()
  t.keys "M-x session.restore_snapshot RET"
  t.settle()
  t.keys "RET"
  wait_for(function() return t.screen():find("with LEVEL=trusted: trust?", 1, true) end, "shell trust")
  t.eq(t.lua "return #ned.terminal.list()", 0, "no shell starts before the answer")
end

restore()
t.keys "C-g"
wait_for(gone, "the cancelled terminal to close")
t.eq(t.lua "return #ned.terminal.list()", 0, "cancellation leaves no hidden shell")
t.ok(not (t.buffer("Messages") or ""):find("not restored", 1, true), "no failed restore placeholder")

restore()
t.keys "M-y"
t.ok(t.term.wait_screen(name, "sh -c 'echo result-$((6*7)); echo main.txt:1:1: error: saved'", 30000), "the saved command is typed")
t.eq(t.lua "return ned.buffer.current().name", name, "the restored terminal is shown")
t.ok(not t.term.screen(name):find("result-42", 1, true), "the suggestion has not run")
t.term.type "RET"
t.ok(t.term.wait_screen(name, "result-42", 10000), "Enter runs the suggestion")

t.ok(t.term.wait_screen(name, "result-42\nmain.txt:1:1: error: saved", 10000), "the restored shell printed a diagnostic")
t.keys "M-m x"
-- The output is scanned off the core, at most every 250 ms of the editor's clock.
wait_for(function()
  t.advance(50)
  return t.lua(("return ned.buffer.get(%q).items:count() > 0"):format(name))
end, "the diagnostic in the terminal's output")
t.keys "M-g n"
t.eq(t.lua [[ return ned.buffer.current().name ]], "main.txt", "the trusted terminal is a diagnostic source")
