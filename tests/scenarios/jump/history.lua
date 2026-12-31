-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Jump history belongs to each window. A new jump clears its forward history.

local t = ned.test
t.scheme "ned-adv360"

local function point()
  return t.lua "return ned.window.current():selections()[1].head"
end
local function buffer()
  return t.lua "return ned.buffer.current().name"
end
local function at(name, pos, what)
  t.eq(buffer(), name, what)
  t.eq(point(), pos, what)
end

t.file("one.txt", ("one\n"):rep(20))
t.file("two.txt", ("two\n"):rep(20))
t.open "one.txt"
t.open "two.txt"
t.keys "{"
at("one.txt", 0, "back to the file visited before")
t.keys "{"
at("scratch", 0, "and to scratch")
t.keys "{"
t.expect_echo "No earlier jump"
t.keys "C-/ 2 }"
at("two.txt", 0, "two steps forward")
t.keys "}"
t.expect_echo "No later jump"

t.keys "g a"
at("two.txt", 80, "`g a` went to the end")
t.open "one.txt"
at("one.txt", 0, "one.txt where it was left")
t.keys "g a"
local mark = t.lua "return ned.window.current():selections()[1].mark"
t.keys "{"
at("one.txt", 0, "back to where `g a` started")
t.eq(t.lua "return ned.window.current():selections()[1].mark", mark, "the mark stays")
t.keys "{"
at("two.txt", 80, "back across buffers, where the visit started")
t.keys "C-/ 2 }"
at("one.txt", 80, "two steps forward")
t.keys "}"
t.expect_echo "No later jump"
t.keys "C-/ 3 {"
at("two.txt", 0, "three steps back")
t.keys "C-/ - {"
at("two.txt", 80, "a negative count goes forward")

t.keys "C-x 2"
t.keys "C-x o"
t.keys "{"
t.expect_echo "No earlier jump"
t.keys "C-x o"
t.keys "{"
at("two.txt", 0, "the first window still goes back")

t.keys "g a"
t.keys "}"
t.expect_echo "No later jump"
t.keys "{"
at("two.txt", 0, "back where `g a` started")
