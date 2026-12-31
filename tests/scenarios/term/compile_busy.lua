-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: proc
-- Starting another build in a busy compilation buffer offers to restart, use another buffer or cancel.

local t = ned.test
t.scheme "ned-adv360"
t.proc.posix_shell()
t.file("demo/.project", "")
t.open(t.file("demo/a.txt", "x\n"))

local function wait_for(ready, what)
  for _ = 1, 500 do
    t.settle()
    if ready() then
      return
    end
    t.proc.run("sleep", "0.02")
  end
  error("timed out waiting for " .. what)
end

local function compile(command)
  t.keys "M-x compile.project RET"
  t.settle()
  t.keys "C-a C-a"
  t.type(command)
  t.keys "RET"
  t.settle()
end

local function has(name, text)
  local b = t.buffer(name)
  return b ~= nil and b:find(text, 1, true) ~= nil
end

-- The first shell ignores the interrupt so its replacement must wait for supervisor exit.
t.file("demo/build.sh", "trap '' INT\necho first-ready\nwhile [ ! -f allow-build-exit ]; do sleep 0.02; done\n")
compile "sh build.sh"
wait_for(function() return has("compile: demo", "\nfirst-ready") end, "the first run")

compile "echo second; sleep 30"
local asked = t.screen()
t.ok(asked:find("is running in compile: demo: k kill and restart", 1, true), "it asks: " .. asked)
t.lua [[ ned.buffer.get("compile: demo").name = "in progress" ]]
t.settle()
t.ok(t.screen():find("is running in in progress: k kill and restart", 1, true), t.screen())
t.lua [[ ned.buffer.get("in progress").name = "compile: demo" ]]
t.keys "n"
wait_for(function() return has("compile: echo", "second") end, "the run in another buffer")
t.ok(has("compile: demo", "first"), "the first run goes on in its buffer")
t.eq(#t.proc.jobs(), 2, "two compilations at once")

compile "echo third; sleep 30"
t.keys "n"
wait_for(function() return has("compile: echo<2>", "third") end, "the run in a third buffer")
t.ok(has("compile: echo", "second"), "the second run goes on")
t.eq(#t.proc.jobs(), 3, "three compilations at once")

compile "echo fourth"
t.keys "C-g"
t.settle()
t.eq(#t.proc.jobs(), 3, "C-g started nothing")
t.ok(not has("compile: demo", "fourth"), "and stopped nothing")

compile "echo fifth"
t.record_screens()
t.keys "k"
t.file("demo/allow-build-exit", "")
wait_for(function()
  return has("compile: demo", "fifth") and has("compile: demo", "Compilation finished")
end, "the restarted run")
t.ok(not has("compile: demo", "first"), "the buffer was erased for the new run")
local frames = table.concat(t.screens(), "\n")
t.ok(frames:find("Stopping sh build.sh", 1, true), "the stopping worker is visible even from another buffer:\n" .. frames:sub(1, 2500))
local history = t.buffer("Messages") or ""
local stopped = assert(history:find("Stopping sh build.sh", 1, true))
local ended = assert(history:find("Compilation ", stopped, true))
local started = assert(history:find("Running echo fifth", stopped, true))
t.ok(ended < started, "exit was recorded before the replacement started")

t.keys "C-x 1"

t.lua [[
  ned.view.current():set_buffer(ned.buffer.get("compile: echo<2>"))
]]
t.settle()
t.keys "g"
t.settle()
local again = t.screen()
t.ok(again:find("running in compile: echo<2>:", 1, true), "g asks about the run it restarts: " .. again)
t.keys "k"
wait_for(function()
  return has("compile: echo<2>", "third") and #t.proc.jobs() == 2
end, "the rerun of the third compilation")
t.ok(not has("compile: echo<3>", "third"), "it reran in its own buffer")
