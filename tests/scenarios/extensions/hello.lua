-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- ext: api, proc
-- The example extension registers commands and options, recovers from a crash and limits restarts.

local t = ned.test
t.scheme "ned-adv360"

local server = t.api.start()
local program = t.exe(server.cli:match("^(.*)/[^/]+$") .. "/ned-ext-hello")
local built = io.open(program, "rb")
t.ok(built, "the example extension is built beside ned-editor (cargo build -p ned-ext)")
built:close()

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

local function state()
  return t.lua [[ local e = ned.extension.list()[1]; return e and e.state ]]
end

local function bound()
  return t.lua [[ return ned.keymap.lookup("C-S-r").cmd ]] == "hello.greet"
end

local ok, err = t.config(([[ ned.extension.add("hello", { program = %q }) ]]):format(program))
t.ok(ok, err)
wait_for(bound, "the extension's binding")
t.eq(state(), "running")
t.eq(t.lua [[ return ned.command.describe("hello.greet").doc ]], "Greets you from the example extension.")

t.keys "C-S-r"
wait_for(function() return t.echo():find("Hello from the hello extension", 1, true) end, "the answer")

t.eq(t.lua [[ return ned.opt.hello.greeting ]], "Hello")
t.lua [[ ned.opt.hello.greeting = "Howdy" ]]
t.proc.run("sleep", "0.1")
t.keys "C-S-r"
wait_for(function() return t.echo():find("Howdy from the hello extension", 1, true) end, "the new greeting")

t.file("three.txt", "one\ntwo\nthree\n")
t.open "three.txt"
t.keys "M-x"
t.type "hello.lines"
t.keys "RET"
wait_for(function() return t.echo():find("The buffer has 3 lines", 1, true) end, "the line count")

t.file("large.txt", ("1234567890123456"):rep(524288) .. "\nend\n")
t.open "large.txt"
t.keys "M-x"
t.type "hello.lines"
t.keys "RET"
wait_for(function() return t.echo():find("The buffer has 2 lines", 1, true) end, "a large buffer's line count")

local pid = t.lua [[ return ned.extension.list()[1].pid ]]
t.ok(pid, "its process")
t.keys "M-x"
t.type "hello.crash"
t.keys "RET"
wait_for(function()
  return (t.buffer("Messages") or ""):find("Extension hello stopped (exit code 101: hello: crashing on purpose); starting it again", 1, true)
end, "the crash report")
wait_for(function() return state() == "running" and bound() end, "the restart")
t.ok(t.lua [[ return ned.extension.list()[1].pid ]] ~= pid, "a new process")
t.eq(t.lua [[ return ned.extension.list()[1].restarts ]], 1)
t.eq(t.lua [[ return ned.opt.hello.greeting ]], "Howdy", "the user's value outlives the run")
t.keys "C-S-r"
wait_for(function() return t.echo():find("Howdy from the hello extension", 1, true) end, "the restarted answer")

t.keys "M-x"
t.type "extensions.list"
t.keys "RET"
t.settle()
local listed = t.buffer("extensions")
t.ok(listed:find("hello +running", 1), listed)
t.ok(listed:find("last stop: exit code 101: hello: crashing on purpose", 1, true), listed)

local function pid_now()
  return t.lua [[ return ned.extension.list()[1].pid ]]
end
for crash = 2, 3 do
  wait_for(function() return state() == "running" and bound() end, "run " .. crash)
  local before = pid_now()
  t.keys "M-x"
  t.type "hello.crash"
  t.keys "RET"
  wait_for(function() return pid_now() ~= before end, "crash " .. crash)
end
wait_for(function() return state() == "failed" end, "the extension given up")
local messages = t.buffer("Messages") or ""
t.ok(messages:find("crashed 3 times in a minute", 1, true), "the last report says so")
local _, reports = messages:gsub("Extension hello stopped %(exit code 101: hello: crashing on purpose%)", "")
t.eq(reports, 3, "each crash is reported on its own: " .. messages)
t.eq(t.lua [[ return ned.extension.list()[1].error ]], "exit code 101: hello: crashing on purpose")
t.ok(not bound(), "its binding went with its process")
t.lua [[ ned.extension.restart("hello") ]]
wait_for(function() return state() == "running" and bound() end, "the restart by hand")
