-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: pointer

local t = ned.test
t.scheme "emacs"
t.lua [[ ned.opt.space.buffers = "own" ]]
local function mark_row(name)
  t.settle()
  local list = t.buffer(t.lua "return ned.buffer.current().name")
  local at = assert(list:find(name, 1, true)) - 1
  t.lua(("ned.window.current():set_selections { %d }"):format(at))
  t.keys "d"
end
local function mark(name)
  t.open(t.file(name, name))
  t.keys "C-x C-b"
  mark_row(name)
  return t.lua "return ned.frame.current().id"
end

t.open(t.file("inherited.txt", "inherited.txt"))
local first = mark("first.txt")
t.keys "C-x 5 2"
mark_row("inherited.txt")
t.keys "x"
t.settle()
t.eq(t.buffer("inherited.txt"), nil)
t.expect_text("first.txt", "first.txt")
t.lua [[ ned.space.switch("other") ]]
local second = mark("second.txt")
t.ext("pointer", "focus", second, false)
t.ext("pointer", "focus", first, true)
t.settle()
t.keys "x"
t.settle()
t.eq(t.buffer("first.txt"), nil)
t.expect_text("second.txt", "second.txt")
