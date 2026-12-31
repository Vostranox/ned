-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Dired searches marked files for a regexp and compresses or expands the file at point.
-- ext: proc

local t = ned.test
t.area_keys()

local a = t.file("find/a.txt", "one needle\ntwo\nthree needle\n")
local dir = a:match("^(.*)/a%.txt$")
t.file("find/sub/b.txt", "needle in b\n")
t.file("find/c.txt", "nothing\n")
local listing = t.lua(([[ return ned.dir.open(%q).name ]]):format(dir))
t.settle()

local function goto_name(name)
  local s = t.buffer(listing)
  local at = s:find(" " .. name .. "\n", 1, true)
  assert(at, "no line of " .. name .. "\n" .. s)
  t.lua(("ned.view.current():set_selections({ %d })"):format(at))
end

local function wait_for(ready, what)
  for _ = 1, 500 do
    t.settle()
    if ready() then
      return
    end
    t.proc.run("sleep", "0.02")
  end
  error("timed out waiting for " .. what .. "\n" .. t.screen())
end

goto_name "a.txt"
t.keys "m"
goto_name "sub"
t.keys "m"
t.keys "A"
t.ok(t.screen():find("Search marked files (regexp)", 1, true), t.screen())
t.type "need+le"
t.keys "RET"
local function list()
  for _, b in ipairs(t.lua "local out = {} for _, b in ipairs(ned.buffer.list()) do out[#out + 1] = b.name end return out") do
    if b:find("results", 1, true) then
      return t.buffer(b) or ""
    end
  end
  return ""
end
wait_for(function()
  return list():find("sub/b.txt:1:needle in b", 1, true) ~= nil
end, "the location list")
local shown = list()
t.ok(shown:find("a.txt:1:one needle", 1, true) and shown:find("a.txt:3:three needle", 1, true), shown)
t.ok(not shown:find("c.txt", 1, true), "an unmarked file is not searched")

t.keys "q"
t.eq(t.lua "return ned.window.current().buffer.name", listing, "q went back to the listing")
t.keys "U"
goto_name "c.txt"
t.keys "Z"
wait_for(function()
  return t.proc.run("test", "-e", dir .. "/c.txt.gz").code == 0
end, "c.txt.gz")
t.ok(t.proc.run("test", "-e", dir .. "/c.txt").code ~= 0, "gzip replaced the file")
