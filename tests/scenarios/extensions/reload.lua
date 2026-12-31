-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- ext: api, proc
-- Reloading an extension starts its replacement while the old process is still shutting down.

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

local function running()
  return t.lua [[ local e = ned.extension.list()[1]
                  return e and e.state == "running" and ned.keymap.lookup("C-S-r").cmd == "hello.greet" and e.pid ]]
end

-- Windows lacks the signals the shell ignores, so cmd waits instead.
local shell, args = "/bin/sh", { "-c", ("trap '' TERM; %s; sleep 3"):format(program) }
if t.windows then
  shell, args = "cmd.exe", { "/D", "/C", program:gsub("/", "\\") .. " & ping -n 4 127.0.0.1 >nul" }
end
local ok, err = t.config(([[
ned.extension.add("hello", {
  program = %q,
  args = %s,
})
]]):format(shell, t.source(args)))
t.ok(ok, err)
wait_for(running, "the first run")
local first = running()

t.keys "M-x"
t.type "settings.reload"
t.keys "RET"
wait_for(function() return running() and running() ~= first end, "the run after the reload")
if t.windows then
  t.proc.run("sleep", "3.5")
else
  wait_for(function() return t.proc.run("kill", "-0", tostring(math.tointeger(first))).code ~= 0 end, "the old run's end")
  t.proc.run("sleep", "0.1")
end
t.settle()
t.ok(running(), "the new run still runs")
t.eq(t.lua [[ return ned.extension.list()[1].restarts ]], 0, "no restart")
t.eq(t.lua [[ return ned.extension.list()[1].error ]], nil, "no crash")
t.ok(not (t.buffer("Messages") or ""):find("Extension hello stopped", 1, true), t.buffer("Messages"))
t.keys "C-S-r"
wait_for(function() return t.echo():find("Hello from the hello extension", 1, true) end, "the new run's answer")
