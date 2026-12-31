-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Saving writes the cleaned text and leaves cleanup as a separate undo step.

local t = ned.test
t.scheme "ned-adv360"
local path = t.file("w.txt", "abc\n")
t.open "w.txt"

local function modified() return t.lua "return ned.buffer.current().modified" end
local function marked()
  local line = t.lua "return ned.modeline.format()"
  return line:find("w.txt ●", 1, true) ~= nil
end

t.keys "o t"
t.type " def  "
t.keys "ESC"
t.eq(marked(), true, "the mode line marks the modified buffer")
t.keys "C-x C-s"
t.settle()
t.eq(modified(), false, "a save that trimmed blanks leaves the buffer unmodified")
t.eq(marked(), false, "the mode line's mark goes with the save")
local f = io.open(path, "rb"); local disk = f:read("a"); f:close()
t.eq(disk, "abc def\n", "the file holds the cleaned-up text")
t.eq(disk, t.lua "return ned.buffer.current():text()", "buffer and file agree")
t.keys "C-x C-s"
t.settle()
t.eq(t.echo(), "(No changes need to be saved)")
t.keys "b"
t.eq(t.lua "return ned.buffer.current():text()", "abc def  \n", "the clean-up is its own undo step")
t.eq(modified(), true, "undoing the clean-up makes the buffer modified again")
t.eq(marked(), true, "and marks it again")

t.open(t.file("encoding.txt", "old  "))
t.keys "C-x RET f 1252 RET"
t.lua [[ned.buffer.current():insert(0, "雪")]]
t.keys "C-x C-s"
t.settle()
t.expect_text("encoding.txt", "雪old  ")
t.keys "b"
t.expect_text("encoding.txt", "old  ")
