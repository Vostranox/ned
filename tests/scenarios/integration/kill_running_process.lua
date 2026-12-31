-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Killing a buffer with a running process requires confirmation.

local t = ned.test
t.area_keys()
t.lua [[ ned.env.set("SHELL", "/bin/sh") ]]

local function wait_for(ready, what)
  for _ = 1, 1000 do
    t.settle()
    if ready() then
      return
    end
    t.proc.run("sleep", "0.02")
  end
  error("timed out waiting for " .. what)
end

t.lua [[ ned.compile.run { command = "sleep 30" } ]]
wait_for(function()
  return #t.proc.jobs() > 0
end, "the job")

local question = 'Buffer "compile" has a running process; kill it?'
t.keys "C-x k"
t.type "compile"
t.keys "RET"
t.ok(t.screen():find(question, 1, true), "the kill asks about the running process")
t.keys "n"
t.ok(t.buffer "compile", "no keeps the buffer")
t.eq(#t.proc.jobs(), 1, "and its job")

t.keys "C-x k"
t.type "compile"
t.keys "RET y"
t.eq(t.buffer "compile", nil, "yes kills the buffer")
t.ok(t.proc.wait_idle(5000), "and its job ends")
