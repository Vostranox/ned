-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Copies between compared files can be undone independently in the receiving buffer.
-- ext: pointer, proc

local t = ned.test
t.scheme "ned-adv360"
t.resize(120, 24)
local a = t.file("left.txt", "alpha\nbeta\ngamma\ndelta\n")
local b = t.file("right.txt", "alpha\nBETA\ngamma\ndelta\nepsilon\n")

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

local function rows(n)
  local text = t.lua(([[ return ned.window.list()[%d]:screen_text() ]]):format(n))
  local out = {}
  for line in (text .. "\n"):gmatch("(.-)\n") do
    out[#out + 1] = line:gsub("\u{b7}", " "):gsub("^%s*%d*%s*", ""):gsub("%s+$", "")
  end
  while #out > 0 and out[#out] == "" do
    out[#out] = nil
  end
  return table.concat(out, "|")
end

local function compare(left, right)
  t.lua(([[ ned.spawn(function() ned.command.run("compare.files", { %q, %q }) end) ]]):format(left, right))
end

local origin = t.lua [[ return ned.buffer.current().name ]]
local gone = t.file("gone.txt", "")
compare(gone, b)
wait_for(function() return windows() == 2 end, "compare an empty file")
t.keys "Q"
wait_for(function() return windows() == 1 end, "leave the empty file open")
t.eq(t.buffer("gone.txt"), "", "the visiting buffer survives the comparison")
assert(os.remove(gone))
for _, path in ipairs({ "", a .. ".missing", gone, a:match("^(.*)[/\\]left.txt$") }) do
  t.lua(([[
    _G.compared = nil
    ned.spawn(function() _G.compared = pcall(ned.command.run, "compare.files", { %q, %q }) end)
  ]]):format(path, b))
  wait_for(function() return t.lua "return _G.compared ~= nil" end, "invalid file check")
  t.eq(t.lua "return _G.compared", false, path)
  t.eq(windows(), 1)
end
for _, toggle in ipairs({ "compare.with_head", "compare.with_index" }) do
  compare(a, b)
  wait_for(function() return windows() == 2 end, "both files")
  t.keys("M-x " .. toggle .. " RET")
  wait_for(function() return windows() == 1 end, "the original layout")
  t.eq(t.lua "return ned.buffer.current().name", origin)
end
t.lua(([[
  local right = ned.window.current():split("right")
  ned.spawn(function() ned.command.run("compare.files", { %q, %q }, { view = right }) end)
]]):format(a, b))
wait_for(function() return windows() == 3 and rows(3):find("BETA", 1, true) end, "comparison in the requested split")
t.eq(t.lua("return ned.window.list()[1].buffer.name"), origin, "the original window is untouched")
t.keys "Q"
t.settle()
t.keys "C-x 1"
t.eq(windows(), 1)
compare(a, b)
wait_for(function() return windows() == 2 and rows(2) == "alpha|BETA|gamma|delta|epsilon" end, "the comparison")
t.eq(rows(1), "alpha|beta|gamma|delta", "left beside right")

t.keys ","
t.keys "C"
wait_for(function() return t.buffer("left.txt") == "alpha\nBETA\ngamma\ndelta\n" end, "the copy")
t.eq(t.buffer("right.txt"), "alpha\nBETA\ngamma\ndelta\nepsilon\n", "the right file as it was")
wait_for(function() return rows(1) == "alpha|BETA|gamma|delta" end, "the comparison after the copy")
t.keys ","
t.keys "R"
wait_for(function() return t.buffer("right.txt") == "alpha\nBETA\ngamma\ndelta\n" end, "the revert")
t.eq(t.buffer("left.txt"), "alpha\nBETA\ngamma\ndelta\n")

t.keys "b"
wait_for(function() return t.buffer("right.txt") == "alpha\nBETA\ngamma\ndelta\nepsilon\n" end, "the right undo")
t.eq(t.buffer("left.txt"), "alpha\nBETA\ngamma\ndelta\n", "the left copy stays")
t.lua [[ ned.window.list()[1]:select() ]]
t.keys "b"
wait_for(function() return t.buffer("left.txt") == "alpha\nbeta\ngamma\ndelta\n" end, "the left undo")
t.eq(t.buffer("right.txt"), "alpha\nBETA\ngamma\ndelta\nepsilon\n", "the right file untouched by it")

t.lua [[ ned.window.list()[2]:select() ]]
t.keys "|"
wait_for(function() return windows() == 1 and rows(1) == "alpha|beta|BETA|gamma|delta|epsilon" end, "inline")
t.keys "g e"
t.keys ","
t.keys "R"
wait_for(function() return t.buffer("right.txt") == "alpha\nbeta\ngamma\ndelta\nepsilon\n" end, "inline revert")
t.keys "Q"
wait_for(function() return windows() == 1 and t.lua [[ return ned.buffer.current().name ]] == origin end,
  "quit restored the original window")
t.eq(t.buffer("right.txt"), "alpha\nbeta\ngamma\ndelta\nepsilon\n", "the edit made inline stays")
t.ok(t.buffer("left.txt"), "a file's buffer stays when its comparison ends")

t.lua [[ ned.tab.new { buffer = ned.buffer.current() } ]]
t.lua [[ ned.option.set("compare.layout", "inline") ]]
compare(a .. ":2-3", b)
wait_for(function() return t.lua [[ return ned.buffer.current().name ]] == "right.txt" end, "the inline comparison")
t.keys "|"
wait_for(function() return windows() == 2 end, "both sides")
t.lua [[ ned.window.list()[1]:select() ]]
t.eq(t.lua("return ned.view.current():selections()[1].head"), #("alpha\n"))
t.eq(t.lua("return ned.view.current():selections()[1].mark"), #("alpha\nbeta\ngamma\n"))

-- The comparison's tab moves to first place. Quit from the popped-out right side.
t.lua [[ ned.tab.close(1); ned.window.list()[2]:select() ]]
t.keys "C-x 5 P"
t.settle()
t.eq(t.lua "return #ned.frame.list()", 2)
t.keys "Q"
t.settle()
t.eq(t.lua("return ned.buffer.current().name"), "right.txt", "the popped-out file stays put")
t.keys "C-x 5 0"
t.settle()
t.eq(t.lua("return ned.buffer.current().name"), origin, "the original tab got its layout back")
t.keys "C-x t <left>"
t.eq(windows(), 1, "tab history kept the window left by the pop-out")
t.eq(t.lua("return ned.buffer.current().name"), "left.txt")
t.keys "C-x t <right>"

local function pop_inline()
  compare(a, b)
  wait_for(function() return t.lua [[ return ned.buffer.current().name ]] == "right.txt" end, "inline")
  t.keys "C-x 5 P"
  t.settle()
  t.eq(t.lua "return #ned.frame.list()", 2)
end

-- A space keeps the original tab while the comparison is in another frame.
t.lua [[ home = ned.frame.current() ]]
pop_inline()
t.lua [[ ned.space.switch("other", home) ]]
t.settle()
t.lua [[ ned.space.switch("main", home) ]]
t.settle()
t.keys "C-x 5 i"
t.eq(t.lua("return ned.buffer.current().name"), "right.txt")
t.keys "Q"
t.settle()
t.eq(t.lua("return ned.buffer.current().name"), origin, "quit after returning to the same space")

-- Reusing the original tab for another comparison takes it out of reach of the first quit.
local function focus(id)
  t.ext("pointer", "focus", t.lua("return ned.frame.current().id"), false)
  t.ext("pointer", "focus", id, true)
  t.settle()
end
pop_inline()
local popped = t.lua "return ned.frame.current().id"
focus(t.lua "return home.id")
compare(t.file("before.txt", "before\n"), t.file("after.txt", "after\n"))
wait_for(function() return t.lua [[ return ned.buffer.current().name ]] == "after.txt" end, "the second pair")
focus(popped)
t.keys "Q"
t.settle()
focus(t.lua "return home.id")
t.eq(t.lua("return ned.buffer.current().name"), "after.txt")
t.keys "|"
wait_for(function() return windows() == 2 end, "the second comparison still works")
