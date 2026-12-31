-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Session recording picks up layout and buffer changes after the debounce interval.
-- ext: proc

local t = ned.test
t.scheme "ned-adv360"

local function wait_for(ready, what)
  for _ = 1, 500 do
    t.settle()
    if ready() then
      return
    end
    t.proc.run("sleep", "0.02")
  end
  error(("timed out waiting for %s\n%s"):format(what, t.buffer("Messages") or ""))
end

local state = t.lua "return ned.dirs.state"
local function recorded()
  return t.lua [[
    local names = {}
    for _, b in ipairs(ned.session.recorded().buffers or {}) do names[#names + 1] = '"' .. b.name .. '"' end
    return table.concat(names, " ")
  ]]
end

local a = t.file("rec/a.txt", "alpha\n")
t.open(a)
t.keys "M-x session.save RET"
wait_for(function() return recorded():find('"a.txt"', 1, true) ~= nil end, "the saved session")
local snapshots = t.proc.run("ls", state .. "/session/snapshots").stdout
t.ok(snapshots:find("^%d+%.json\n$"), "one snapshot: " .. snapshots)

-- Settling advances the manual clock through the two-second debounce.
t.open(t.file("rec/b.txt", "beta\n"))
wait_for(function() return recorded():find('"b.txt"', 1, true) ~= nil end, "the recording after the change")
t.eq(t.proc.run("ls", state .. "/session/snapshots").stdout, snapshots, "the next snapshot waits 15 minutes")

local function notes()
  return t.lua [[
    for _, b in ipairs(ned.session.recorded().buffers) do
      if b.name == "scratch" then return b.data.text end
    end
  ]]
end

t.lua [[ ned.opt.session.save_scratch = true ]]
t.settle()
t.lua [[ ned.buffer.get("scratch"):insert(0, "notes") ]]
t.settle()
t.eq(notes(), "notes", "the session keeps an edit to a hidden scratch buffer")
t.lua [[ local b = ned.buffer.get("scratch") b:delete(0, b:len()) ]]
t.settle()
t.eq(notes(), "", "clearing the scratch buffer also updates the session")
