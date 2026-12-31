-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- size: 100x24

-- The undo graph emphasizes the path to the current state and dims the other branches.

local t = ned.test
t.scheme "ned-adv360"
t.file("u.txt", "")
t.open "u.txt"

-- Each call is its own command, so each makes its own state.
local function append(s)
  t.lua(([[ local b = ned.window.current().buffer; b:insert(b:len(), %q) ]]):format(s))
end

local function save()
  t.keys "C-x C-s"
  t.settle()
end

append "x\n"
append "A\n"
append "B\n"
save()
append "C\n"
t.keys "C-x u h h RET"
append "D\n"
append "E\n"
save()
t.keys "C-x u h h RET"
append "F\n"
t.keys "C-x u p"
t.settle()
t.eq(t.buffer("u.txt"), "x\nA\nD\n", "the buffer shown in D")
t.eq(t.buffer("undo-tree u.txt"), "○──○──○──○──○\n      ├──●──○\n      └──○\n", "vundo's text")
