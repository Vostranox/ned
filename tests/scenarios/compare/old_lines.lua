-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Read-only lines in an inline diff participate in cursor movement, selection and copying.
-- ext: clip, git, pointer, proc

local t = ned.test
t.scheme "ned-adv360"
t.resize(100, 30)
t.ext("clip", "install")
t.lua [[ ned.option.set("compare.layout", "inline") ]]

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

local function at()
  local found
  for row in t.screen():gmatch("[^\n]+") do
    found = row:match("old %d+:%d+") or row:match("%d+:%d+") or found
  end
  return found
end

local function point()
  return t.lua [[
    local b = ned.buffer.current()
    local lc = b:line_col(ned.window.current():selections()[1].head)
    return b.name .. " " .. lc.line .. ":" .. lc.col
  ]]
end

local old = t.file("old.txt", "first\none\n\ttwo\nthree\nkeep\ngone\n")
local new = t.file("new.txt", "one\n2\nthree\nkeep\n")
t.lua(([[ ned.spawn(function() ned.command.run("compare.files", { %q, %q }) end) ]]):format(old, new))
wait_for(function() return t.screen():find("gone", 1, true) ~= nil end, "the old lines woven in")
t.eq(windows(), 1, "inline: one window")

t.keys "e"
t.eq(at(), "old 1:0", "on `first`, woven above the first line")
t.keys "e"
t.expect_echo "Beginning of buffer"
t.eq(at(), "old 1:0", "the cursor stays on it")
t.keys "a"
t.eq(at(), "1:0", "down onto `one`")

t.keys "i i a"
t.eq(at(), "old 3:2", "on `    two`, column 2")
t.keys "o"
t.eq(at(), "old 3:7", "the row's end")
t.keys "j"
t.eq(at(), "old 3:0", "the row's start")
t.keys "c"
t.eq(at(), "old 3:7", "a word on: the end of `two`")
t.keys "d"
t.eq(at(), "old 3:4", "a word back: its start")
t.keys "a"
t.eq(at(), "2:1", "out onto `2`, as far as its text goes")
t.keys "e"
t.eq(at(), "old 3:4", "back in, the goal column kept")

t.keys "t R"
t.eq(t.lua "return ned.modal.current()", "insert", "R stays in insert state on the old line")
t.expect_echo "The old lines are read-only: C copies the hunk, R puts it back"
t.keys "ESC"
t.eq(t.buffer("new.txt"), "one\n2\nthree\nkeep\n", "the new file unchanged")
t.eq(at(), "old 3:4", "the cursor still on the old line")

t.keys "n a l"
t.eq(t.ext("clip", "clipboard"), "two\n2", "the old line's rest and the new line's start")

t.keys "g e"
t.keys ","
t.eq(at(), "old 3:0", "the next hunk's old line")
t.keys "g g 2 RET"
t.eq(at(), "2:0", "`goto.line` 2: off the old line, onto its anchor")
t.keys "e"
t.eq(at(), "old 3:0", "back on `two`")
t.keys ","
t.eq(at(), "old 6:0", "`gone`, below the last line")
t.keys "a"
t.eq(at(), "5:0", "onto the empty line after the last")
t.keys "e"
t.eq(at(), "old 6:0")
t.keys "M-<"
t.eq(at(), "5:0", "the buffer's end, `gone`'s anchor: the end key goes there")

t.keys ")"
t.eq(at(), "old 1:0", "a half page up: on `first`")

t.keys "g e"
t.click { buffer = "new.txt", row = 0, col = 3 }
t.eq(at(), "old 1:3", "the click's cell of `first`")
t.ext("pointer", "press", { buffer = "new.txt", row = 0, col = 1 })
t.ext("pointer", "move", { buffer = "new.txt", row = 1, col = 2 })
t.ext("pointer", "release", { buffer = "new.txt", row = 1, col = 2 })
t.eq(at(), "1:2")
t.keys "l"
t.eq(t.ext("clip", "clipboard"), "irst\non", "the drag from the old line into `one`")
t.ext("pointer", "press", { buffer = "new.txt", row = 3, col = 1 })
t.ext("pointer", "move", { buffer = "new.txt", row = 2, col = 5 })
t.ext("pointer", "release", { buffer = "new.txt", row = 2, col = 5 })
t.eq(at(), "old 3:5", "the drag's end on the old line")
t.keys "l"
t.eq(t.ext("clip", "clipboard"), "wo\n2", "up from `2` into `two`: the old line's rest from its `w`")
t.eq(t.ext("clip", "state").ring[1], "wo\n2", "the kill ring has it too")

t.keys "t"
t.lua [[
  ned.opt.editing.collapse_selection = true
  ned.view.current():set_selections({ 1, 9 })
]]
t.click { buffer = "new.txt", row = 2, col = 5 }
t.eq(t.lua "return #ned.view.current():selections()", 1, "only the primary cursor remains")
t.eq(at(), "old 3:5", "the cursor stands on the old line")
t.type "X"
t.expect_echo "The old lines are read-only: C copies the hunk, R puts it back"
t.eq(t.buffer("new.txt"), "one\n2\nthree\nkeep\n", "typing changed neither cursor's text")
t.keys "ESC"
t.lua [[ ned.opt.editing.collapse_selection = false ]]

t.click { buffer = "new.txt", row = 2, col = 5 }
t.keys "RET"
t.eq(windows(), 2, "side by side")
t.eq(point(), "old.txt 3:2", "on `\ttwo` at its `w`, the old side's window selected")
t.keys "|"
t.eq(windows(), 1, "inline again")

t.keys "g e e i i"
t.eq(at(), "old 1:2", "on `first` again")
t.keys "t RET"
t.eq(windows(), 2, "side by side from insert state")
t.eq(point(), "old.txt 1:2")
t.keys "|"
t.keys "ESC"
t.keys "Q"
t.settle()

local both = t.file("both.txt", "start\nold1\nkeep\nold2\n")
local kept = t.file("kept.txt", "start\nkeep\n")
t.lua(([[ ned.spawn(function() ned.command.run("compare.files", { %q, %q }) end) ]]):format(both, kept))
wait_for(function() return t.screen():find("old2", 1, true) ~= nil end, "deletions on both sides of keep")
t.keys "g e , ,"
t.eq(at(), "old 4:0", "the second deletion is below the same surviving line")
t.keys "R"
wait_for(function() return t.buffer("kept.txt") == "start\nkeep\nold2\n" end, "restore only the second deletion")
t.keys "Q"
t.settle()

local before = { "start" }
for i = 1, 80 do
  before[#before + 1] = ("removed %02d"):format(i)
end
before[#before + 1] = "end"
local left = t.file("long-old.txt", table.concat(before, "\n") .. "\n")
local right = t.file("short-new.txt", "start\nend\n")
t.lua(([[ ned.spawn(function() ned.command.run("compare.files", { %q, %q }) end) ]]):format(left, right))
wait_for(function() return t.screen():find("removed", 1, true) ~= nil end, "a full page of old lines")
t.keys "g e"
for _, notch in ipairs({ 1, 1, -1 }) do
  t.ext("pointer", "notch", notch)
  t.ok(at():match("^old "), t.screen())
end
local body = t.lua "return ned.window.current():screen_text()"
t.ok(body:match("^[^\n]*removed 03"), body)
t.keys "Q"
t.settle()

local dir = t.git.fixture("notes"):gsub("\\", "/")
t.file(dir .. "/notes.txt", "alpha\ngamma\n")
t.lua [[ ned.option.set("compare.inline_head", true) ]]
t.open(dir .. "/notes.txt")
wait_for(function() return t.screen():find("beta", 1, true) ~= nil end, "notes.txt inline against HEAD")
t.lua [[ ned.option.set("compare.inline_head", false) ]]
t.settle()
t.ok(not t.screen():find("beta", 1, true), t.screen())
t.lua [[ ned.option.set("compare.inline_head", true) ]]
wait_for(function() return t.screen():find("beta", 1, true) ~= nil end, "the comparison returns")
t.keys "g e a"
t.eq(at(), "old 2:0", "on `beta`, woven above `gamma`")
t.keys "t"
t.type "x"
t.expect_echo "The old lines are read-only: C copies the hunk, R puts it back"
t.keys "ESC R"
wait_for(function() return t.buffer("notes.txt") == "alpha\nbeta\ngamma\n" end, "`R` on the old line")

-- Expose the old side, then give it a file of its own.
t.lua [[ ned.spawn(function() ned.command.run("compare.layout_toggle") end) ]]
wait_for(function() return windows() == 2 end, "the snapshot beside the file")
t.lua [[
  ned.window.list()[1]:select()
  ned.buffer.current().read_only = false
]]
local copy = dir .. "/copy.txt"
t.lua(([[ ned.spawn(function() ned.command.run("file.write", { %q }) end) ]]):format(copy))
wait_for(function() return t.lua("return ned.buffer.current().path") == copy end, "Save As on the old side")
t.lua [[ ned.buffer.current():insert(0, "copy ") ]]
t.lua [[ ned.option.set("compare.inline_head", false) ]]
t.settle()
t.expect_text("copy.txt", "copy alpha\nbeta\ngamma\n")
t.eq(t.lua("return ned.buffer.get('copy.txt').modified"), true)

t.lua [[
  ned.window.list()[2]:select()
  ned.buffer.current():insert(0, "new ")
  ned.option.set("compare.inline_head", true)
]]
wait_for(function() return t.buffer("notes.txt @ HEAD") ~= nil end, "a fresh snapshot")
t.lua [[
  local b = ned.buffer.get("notes.txt @ HEAD")
  b.read_only = false
  b:insert(0, "draft ")
]]
t.lua [[ ned.option.set("compare.inline_head", false) ]]
t.settle()
t.expect_text("notes.txt @ HEAD", "draft alpha\nbeta\ngamma\n")
t.eq(t.lua("return ned.buffer.get('notes.txt @ HEAD').modified"), true)
