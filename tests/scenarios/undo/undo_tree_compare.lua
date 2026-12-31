-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Comparing an undo state with its parent or a marked state preserves the current buffer version.
-- ext: proc

local t = ned.test
t.scheme "ned-adv360"
t.resize(120, 24)
t.file("u.txt", "one\ntwo\nthree\n")
t.open "u.txt"

local function text()
  return t.buffer("u.txt")
end

local function wait_for(ready, what)
  for _ = 1, 300 do
    t.settle()
    if ready() then
      return
    end
    t.proc.run("sleep", "0.02")
  end
  error(("timed out waiting for %s\n%s\n%s"):format(what, t.screen(), t.buffer("Messages") or ""))
end

local function shown()
  return t.lua [[
    local names = {}
    for _, w in ipairs(ned.window.list()) do names[#names + 1] = w.buffer.name end
    return table.concat(names, "|")
  ]]
end

-- Each call is its own command, so each makes its own state.
local function replace(from, to)
  t.lua(([[
    local b = ned.window.current().buffer
    local at = b:text(0, b:len()):find(%q, 1, true) - 1
    b:transaction(function(tx)
      tx:delete(at, at + %d)
      tx:insert(at, %q)
    end)
  ]]):format(from, #from, to))
end

replace("one", "ONE")
replace("three", "THREE")
t.eq(text(), "ONE\ntwo\nTHREE\n")

t.keys "C-x u h h m i i E"
wait_for(function() return shown() == "u.txt [mod 0]|u.txt" end, "the marked state beside the buffer")
t.eq(t.buffer("u.txt [mod 0]"), "one\ntwo\nthree\n", "the marked state's text")
t.eq(t.lua [[ return ned.buffer.get("u.txt [mod 0]").read_only ]], true, "the state is read-only")
t.eq(t.lua [[ return ned.window.current().buffer.name ]], "u.txt", "the buffer's window is selected")

t.lua [[ ned.window.current():set_selections({ 0 }) ]]
t.keys "R"
wait_for(function() return text() == "one\ntwo\nTHREE\n" end, "R: the state's first line into the buffer")
t.keys "Q"
wait_for(function() return shown() == "u.txt" end, "the comparison ends")
t.eq(t.buffer("u.txt [mod 0]"), nil, "the state's buffer goes with it")
t.eq(text(), "one\ntwo\nTHREE\n")

t.keys "C-x u E"
wait_for(function() return shown() == "u.txt [mod 2]|u.txt" end, "the parent's state")
t.eq(t.buffer("u.txt [mod 2]"), "ONE\ntwo\nTHREE\n", "the parent: the state before the revert")
t.keys "Q"
wait_for(function() return shown() == "u.txt" end, "the end")
