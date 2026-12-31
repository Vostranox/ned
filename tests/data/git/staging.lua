-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- A staging comparison of the demo repository's a.txt, and what became of the text typed into its index side.
local t = ned.test
local g = dofile(t.root() .. "/tests/data/git/prompt-at-point.lua")
t.resize(200, 40)
local s = { g = g, side = "a.txt @ index", copy = "a.txt (not staged)" }

function s.windows()
  return t.lua "return #ned.window.list()"
end

function s.current()
  return t.lua "return ned.buffer.current().name"
end

function s.select(name)
  for _ = 2, s.windows() do
    if s.current() ~= name then t.keys "C-x o" end
  end
  t.eq(s.current(), name)
end

function s.open(command)
  g.command(command or "git.compare_stage")
  g.wait(function()
    return t.lua "local s = ned.picker.session(); return s and s.current" == "a.txt"
  end, "the file prompt")
  t.keys "RET"
end

function s.compare(command)
  s.open(command)
  g.wait(function() return s.windows() == 2 and t.buffer(s.side) ~= nil end, "the comparison")
end

function s.insert(line, name)
  t.lua(("ned.buffer.get(%q):insert(0, %q)"):format(name or s.side, line .. "\n"))
end

function s.staged()
  return t.git.git(g.dir, "show", ":a.txt").stdout
end

function s.get(name, field)
  return t.lua(("local b = ned.buffer.get(%q); return b and b[%q]"):format(name, field))
end

function s.kill(name)
  t.lua(("local b = ned.buffer.get(%q); ned.spawn(function() b:kill() end)"):format(name))
  t.settle()
end

function s.quiet()
  t.ok(t.git.wait(20000), "git is quiet")
  t.settle()
end

-- Runs `act` and waits until `Messages` says `text` once more.
function s.says(text, act)
  local function count()
    local n, at = 0, 1
    while true do
      local _, last = (t.buffer "Messages"):find(text, at, true)
      if not last then return n end
      n, at = n + 1, last + 1
    end
  end
  local before = count()
  act()
  g.wait(function() return count() > before end, "Messages should say " .. text .. ":\n" .. t.buffer "Messages")
end

return s
