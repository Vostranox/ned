-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: proc

-- Results lists inherit navigation keys. Process commands require an actual compilation.

local t = ned.test
t.scheme "ned-adv360"
t.proc.posix_shell()
local marker = t.file("ran.txt", "")
local function runs()
  local f = assert(io.open(marker))
  local _, n = f:read("a"):gsub("RAN\n", "")
  f:close()
  return n
end
local function bound(keys)
  return t.lua(("local l = ned.keymap.lookup(%q) return l and tostring(l.cmd) or 'none'"):format(keys))
end

t.lua(([[ ned.compile.run { command = "echo RAN >> %s" } ]]):format(marker))
for _ = 1, 300 do
  t.settle()
  if (t.buffer("compile") or ""):find("\n\nCompilation", 1, true) and runs() == 1 then
    break
  end
  t.proc.run("sleep", "0.02")
end
t.eq(runs(), 1, "the compilation ran once")
t.lua [[ ned.view.current():set_buffer(ned.buffer.get("compile")) ]]
t.settle()
t.eq(bound "g", "compile.recompile", "a compilation buffer's g runs it again")
t.eq(bound "C-c C-k", "compile.kill", "and C-c C-k stops it")

t.lua [[
  local buf = ned.list.create { name = "references", mode = "results", text = "a.rs:1: alpha\n" }
  ned.list.show(buf, "here")
]]
t.settle()
t.eq(t.lua [[ return ned.buffer.current().mode ]], "results", "a results list no command filled")
t.eq(bound "g", "list.refresh", "g refreshes the list")
for _, keys in ipairs { "t", "C-c C-s", "C-c C-k" } do
  t.ok(bound(keys) ~= "compile.send_input" and bound(keys) ~= "compile.kill", keys .. " is no process key here")
end
t.eq(bound ",", "list.next", ", steps from point")
t.eq(bound ".", "list.previous", ". steps back")
t.eq(bound "n", "list.next", "n steps from point")
t.eq(bound "p", "list.previous", "p steps back")
t.keys "g"
for _ = 1, 25 do
  t.settle()
  t.proc.run("sleep", "0.02")
end
t.eq(runs(), 1, "g in the list started no compilation")
