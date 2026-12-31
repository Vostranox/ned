-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- The queue runs chgrp and chown once each for both marked files.
-- Fakes on PATH log their arguments. Chmod takes a symbolic mode and touch a timestamp.
-- ext: proc

local t = ned.test
t.area_keys()

local a = t.file("attrs/a.txt", "a\n")
local dir = a:match("^(.*)/a%.txt$")
t.file("attrs/b.txt", "b\n")
local log = dir .. "/../calls.log"
local fakes = {}
for _, name in ipairs({ "chgrp", "chown" }) do
  fakes[#fakes + 1] = t.file("bin/" .. name, ('#!/bin/sh\necho "%s $*" >> %q\n'):format(name, log))
end
t.eq(t.proc.run("chmod", "+x", (table.unpack or unpack)(fakes)).code, 0)
local bin = fakes[1]:match("^(.*)/[^/]*$")
t.lua(([[ ned.env.set("PATH", %q .. ":/usr/bin:/bin") ]]):format(bin))

local listing = t.lua(([[ return ned.dir.open(%q).name ]]):format(dir))
t.settle()

local function goto_name(name)
  local s = t.buffer(listing)
  local at = s:find(" " .. name .. "\n", 1, true)
  assert(at, "no line of " .. name)
  t.lua(("ned.view.current():set_selections({ %d })"):format(at + 1))
end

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

local function calls()
  return t.proc.run("cat", log).stdout
end

local function ended(message)
  wait_for(function()
    return (t.buffer "Messages" or ""):find(message, 1, true) ~= nil
  end, message)
end

goto_name "a.txt"
t.keys "m"
goto_name "b.txt"
t.keys "m"

if t.windows then
  t.keys "G"
  wait_for(function()
    return (t.echo() or ""):find("Windows files have no group to change", 1, true) ~= nil
  end, "G's refusal")
  t.keys "O"
  wait_for(function()
    return (t.echo() or ""):find("Windows changes a file's owner in its Security settings, not here", 1, true) ~= nil
  end, "O's refusal")
  t.eq(t.proc.run("test", "-e", log).code ~= 0, true, "no chgrp or chown ran")
else
  local function both_files(command)
    return ("%s %s/a.txt %s/b.txt\n"):format(command, dir, dir)
  end

  t.keys "G"
  t.ok(t.screen():find("Change Group of * [2 files] to", 1, true), t.screen())
  t.type "staff"
  t.keys "RET"
  ended "Changed the group of 2 files"
  t.eq(calls(), both_files("chgrp -- staff"))

  local group = t.proc.run("ls", "-ld", dir .. "/b.txt").stdout:match("^%S+%s+%S+%s+%S+%s+(%S+)")
  t.keys "G"
  t.keys "RET"
  wait_for(function()
    return calls() == both_files("chgrp -- staff") .. both_files("chgrp -- " .. group)
  end, "the group of the file at point")

  t.lua "ned.view.current():set_selections({ 1 })"
  t.keys "G"
  t.keys "RET"
  t.settle()
  local said = t.screen() .. (t.buffer "Messages" or "")
  t.ok(said:find("No Group specified", 1, true), said)

  t.keys "O"
  t.ok(t.screen():find("Change Owner of * [2 files] to", 1, true), t.screen())
  t.type "1000"
  t.keys "RET"
  ended "Changed the owner of 2 files"
  t.ok(calls():find(both_files("chown -- 1000"), 1, true), calls())
end

if t.windows then
  -- A Windows file's mode is its read-only attribute: `a-w` sets it, `u+w` clears it.
  t.keys "U"
  goto_name "a.txt"
  t.keys "M"
  t.ok(t.screen():find("Change mode of a.txt to", 1, true), t.screen())
  t.type "a-w"
  t.keys "RET"
  wait_for(function()
    return t.stat(a).mode == "444"
  end, "the read-only attribute")
  ended "a.txt: now read-only"
  t.keys "M"
  t.type "u+w"
  t.keys "RET"
  wait_for(function()
    return t.stat(a).mode == "666"
  end, "the read-only attribute cleared")
  ended "a.txt: now writable"
else
  t.keys "U"
  goto_name "a.txt"
  t.proc.run("chmod", "644", a)
  t.keys "M"
  t.ok(t.screen():find("Change mode of a.txt to", 1, true), t.screen())
  t.type "g+w,o-r"
  t.keys "RET"
  wait_for(function()
    return t.stat(a).mode == "660"
  end, "the new mode")
  ended "Changed the mode of 1 file"
end

t.keys "T"
t.ok(t.screen():find("Change Timestamp of a.txt to (default now)", 1, true), t.screen())
t.type "200102030405.06"
t.keys "RET"
wait_for(function()
  return os.date("%Y-%m-%d %H:%M:%S", math.floor(t.stat(a).mtime)) == "2001-02-03 04:05:06"
end, "the new time")
