-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- ext: proc
-- Closing the last workspace buffer releases its server even with a restart question pending.
local t = ned.test
t.scheme "ned-adv360"
local function jobs()
  local n = 0
  for _, label in ipairs(t.proc.jobs()) do
    if label:match("^lsp ") then n = n + 1 end
  end
  return n
end

local function server_job()
  return t.lua [[
    for _, job in ipairs(ned.job.list()) do
      if job.label:match("^lsp lifetime ") then return job.id end
    end
  ]]
end

local baseline = jobs()
t.file(".project", "")
local a = t.file("one.rs", "fn one() {}\n")
local b = t.file("two.rs", "fn two() {}\n")
t.lua(([[ ned.lsp.register { name = "lifetime", modes = { "rust" }, cmd = { %q } }
          ned.lsp.enable(true) ]]):format(t.lsp.server()))
t.open(a)
t.open(b)
for _ = 1, 200 do
  t.settle()
  if t.lua [[
    local a = ned.lsp.server(ned.buffer.get("one.rs"))
    local b = ned.lsp.server(ned.buffer.current())
    return a and b and a.status == "running" and b.status == "running"
  ]] then break end
  t.proc.run("sleep", "0.02")
end
t.eq(jobs(), baseline + 1, "the files share one workspace server")
local id = server_job()
t.ok(id, "the workspace job has started")
local function close(name)
  t.lua(("ned.spawn(function() ned.buffer.get(%q):kill() end)"):format(name))
end
close("one.rs")
t.advance(3000)
t.settle()
t.eq(jobs(), baseline + 1, "the second file still owns the server")
close("two.rs")
t.open(a)
t.advance(3000)
t.settle()
t.eq(server_job(), id, "a quick reopen reused the same workspace process")
t.open(t.file("notes.txt", ""))
t.keys "M-x env.set RET"
t.type "NED_LSP_LIFETIME"
t.keys "M-RET"
t.type "changed"
t.keys "RET"
t.settle()
t.ok(t.screen():find("restart (lsp.restart)?", 1, true), "offered to restart the live server")
close("one.rs")
t.advance(3000)
t.settle()
t.ok(t.proc.wait_idle(10000), "the last workspace buffer released its server")
t.keys "y"
t.settle()
t.ok(not (t.buffer("Messages") or ""):find("[lsp] restarting lifetime", 1, true),
  "confirmation skipped the server that lost its last buffer")
t.eq(jobs(), baseline, "process count returned to baseline")
