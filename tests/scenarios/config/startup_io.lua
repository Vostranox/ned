-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Blocking file reads count toward startup time and are unavailable on reload or eval.

local t = ned.test
t.area_keys()
local notes = t.file("notes.txt", ("line\n"):rep(2000))
local ok, err = t.config(([[
  local notes = %q
  local count = 0
  for _ in io.lines(notes) do count = count + 1 end
  local file = io.open(notes)
  first = file:read("l")
  file:close()
  startup_lines = count
  phase = ned.startup.phase
]]):format(notes))
t.ok(ok, err)
t.eq(t.lua "return startup_lines", 2000, "io.lines read the file while init.lua loaded")
t.eq(t.lua "return first", "line", "a file handle read while init.lua loaded")
t.eq(t.lua "return phase", "init", "ned.startup.phase while init.lua loads")
t.eq(t.lua "return ned.startup.phase", "running", "ned.startup.phase after startup")
t.expect_messages "^%[ned%]%[ok%] init%.lua [%d.]+ ms %([%d.]+ ms reading files%)$"

local function refused(code, what)
  local message = t.lua(("return tostring(select(2, pcall(function() %s end)))"):format(code))
  t.ok(message:find("only while startup files load", 1, true), what .. ": " .. message)
end
refused(("return io.open(%q)"):format(notes), "io.open after startup")
refused(("return io.lines(%q)"):format(notes), "io.lines after startup")
local evaluated = t.lua(([[
  return tostring(select(2, pcall(ned.config.eval, [=[return io.open(%q)]=], { name = "scratch" })))
]]):format(notes))
t.ok(evaluated:find("only while startup files load", 1, true), "an evaluated chunk: " .. evaluated)

t.lua(([[
  ned.spawn(function()
    local text = ned.fs.read(%q)
    fs_bytes = #text
    fs_stat = ned.fs.stat(%q).kind
  end)
]]):format(notes, notes))
t.settle()
t.eq(t.lua "return fs_bytes", 10000, "ned.fs.read reads the file inside a task")
t.eq(t.lua "return fs_stat", "file", "ned.fs.stat")
local outside = t.lua(("return tostring(select(2, pcall(ned.fs.read, %q)))"):format(notes))
t.ok(outside:find("outside a task", 1, true), "ned.fs.read outside a task: " .. outside)
