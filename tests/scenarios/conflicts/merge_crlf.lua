-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

-- The stages use LF. Both choices go into the first conflict with the file's CRLFs.
local t = ned.test
t.scheme "ned-adv360"
t.resize(120, 50)
local path = t.git.fixture("merge-view") .. "/a.txt"
local f = assert(io.open(path, "rb"))
local merged = f:read("a"):gsub("\r?\n", "\r\n")
f:close()
t.file(path, merged)
t.open(path)
t.ok(t.api.wait_screen("ours (HEAD)", 10000), t.screen())
t.keys "m ="
for _ = 1, 200 do
  if t.lua "return #ned.window.list() == 3" then break end
  t.git.wait(50)
  t.settle()
end
t.eq(t.lua "return #ned.window.list()", 3)
t.ok(t.buffer("a.txt @ ours"):find("line 1\nline 2 on main\n", 1, true))
local third = assert(merged:find("line 3\r\n", 1, true))
local tail = merged:sub(third)
t.lua "ned.window.list()[1]:select()"
t.keys "C"
t.settle()
t.eq(t.buffer("a.txt"), "line 1\r\nline 2 on main\r\n" .. tail)
t.lua "ned.window.list()[2]:select()"
t.keys "C"
t.settle()
t.eq(t.buffer("a.txt"), "line 1\r\nline 2 on main\r\nline 2 on topic\r\n" .. tail)
