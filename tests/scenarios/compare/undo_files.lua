-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Undo follows edits made from a window, including copies into the other file.
-- ext: proc

local t = ned.test
t.scheme "ned-adv360"
t.resize(120, 24)
local left = "alpha\nbeta\ngamma\ndelta\n"
local right = "alpha\nBETA\ngamma\nDELTA\n"
local a = t.file("left.txt", left)
local b = t.file("right.txt", right)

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

local function windows()
  return tonumber(t.lua [[ return #ned.window.list() ]])
end

local function texts()
  return t.buffer("left.txt") .. "|" .. t.buffer("right.txt")
end

t.lua(([[ ned.spawn(function() ned.command.run("compare.files", { %q, %q }) end) ]]):format(a, b))
wait_for(function() return windows() == 2 and t.lua [[ return ned.buffer.current().name ]] == "right.txt" end,
  "the comparison")

t.lua "ned.view.current():set_selections({0})"
t.keys ","
t.keys "C"
t.eq(texts(), "alpha\nBETA\ngamma\ndelta\n|" .. right, "the first copy")
t.keys "t"
t.type "x"
t.keys "ESC"
t.eq(texts(), "alpha\nBETA\ngamma\ndelta\n|alpha\nxBETA\ngamma\nDELTA\n", "typed")
t.keys ","
t.keys "C"
local done = "alpha\nBETA\ngamma\nDELTA\n|alpha\nxBETA\ngamma\nDELTA\n"
t.eq(texts(), done, "the second copy")

t.keys "b"
t.eq(texts(), "alpha\nBETA\ngamma\ndelta\n|alpha\nxBETA\ngamma\nDELTA\n", "the second copy undone")
t.keys "b"
t.eq(texts(), "alpha\nBETA\ngamma\ndelta\n|" .. right, "the typing undone")
t.keys "b"
t.eq(texts(), left .. "|" .. right, "the first copy undone")

t.keys "B"
t.eq(texts(), "alpha\nBETA\ngamma\ndelta\n|" .. right, "the first copy redone")
t.keys "B"
t.eq(texts(), "alpha\nBETA\ngamma\ndelta\n|alpha\nxBETA\ngamma\nDELTA\n", "the typing redone")
t.keys "B"
t.eq(texts(), done, "the second copy redone")
t.keys "B"
t.expect_echo("No undone changes to redo")
t.eq(texts(), done)

t.keys "|"
wait_for(function() return windows() == 1 end, "inline")
t.lua "ned.view.current():set_selections({0})"
t.keys ","
t.keys "C"
t.eq(texts(), "alpha\nxBETA\ngamma\nDELTA\n|alpha\nxBETA\ngamma\nDELTA\n", "copied inline")
t.keys "b"
t.eq(texts(), done, "undone inline")
t.keys "B"
t.eq(texts(), "alpha\nxBETA\ngamma\nDELTA\n|alpha\nxBETA\ngamma\nDELTA\n", "redone inline")
t.eq(windows(), 1, "still inline, one window")
