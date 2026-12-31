-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: proc

-- A comparison has its own keys while letters still type in the file.

local t = ned.test
t.scheme "emacs"
t.resize(120, 24)
local old = t.file("old.txt", "alpha\nbeta\ngamma\ndelta\n")
local new = t.file("new.txt", "alpha\nBETA\ngamma\nDELTA\n")
t.open(new)
t.lua(([[ ned.spawn(function() ned.command.run("compare.files", { %q, %q }) end) ]]):format(old, new))

local function press(keys)
  t.keys(keys)
  t.settle()
end
local function wait_for(what, ready)
  for _ = 1, 300 do
    t.settle()
    if ready() then return end
    t.proc.run("sleep", "0.02")
  end
  error(what .. "\n" .. t.screen())
end
local function windows()
  return t.lua [[ return #ned.window.list() ]]
end
local function current()
  return t.lua [[ return ned.buffer.current().name ]]
end

wait_for("side by side", function() return windows() == 2 and current() == "new.txt" end)
press "M-<"
wait_for("the first change", function()
  press "C-c = n"
  return t.lua [[ return ned.view.current():selections()[1].head ]] == 6
end)
press "x"
t.expect_text("new.txt", "alpha\nxBETA\ngamma\nDELTA\n")
wait_for("sent to the old side", function()
  press "C-c = c"
  return t.buffer "old.txt" == "alpha\nxBETA\ngamma\ndelta\n"
end)
wait_for("the other change", function()
  press "C-c = n"
  return t.lua [[ return ned.view.current():selections()[1].head ]] == 18
end)
wait_for("taken back", function()
  press "C-c = r"
  return t.buffer "new.txt" == "alpha\nxBETA\ngamma\ndelta\n"
end)
press "C-c = l"
wait_for("inline", function() return windows() == 1 end)
press "C-c = l"
wait_for("side by side again", function() return windows() == 2 end)
press "C-c = q"
wait_for("ended", function() return windows() == 1 end)
t.eq(current(), "new.txt")
t.ok(t.lua [[ return ned.keymap.lookup("C-c = n").undefined ]], "the keys end with the comparison")
