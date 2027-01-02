-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox

-- The undo tree shows both branches when editing resumes from an earlier state.

local t = ned.test
t.scheme "ned-adv360"
t.file("u.txt", "")
t.open "u.txt"

local function text()
  return t.buffer("u.txt")
end

local function tree()
  return t.buffer("undo-tree u.txt")
end

-- Each call is its own command, so each makes its own state.
local function append(s)
  t.lua(([[ local b = ned.window.current().buffer; b:insert(b:len(), %q) ]]):format(s))
end

append "x"
append "A"
append "B"
t.keys "C-x u h RET"
t.eq(text(), "xA", "back to A")
append "C"
t.eq(text(), "xAC")

t.keys "C-x u"
t.eq(tree(), "○──○──○──○\n      └──●\n", "C under A, B on A's row")
t.keys "h"
t.eq(text(), "xA", "h: C's parent")
t.keys "i"
t.eq(text(), "xAC", "i: back to the newest child")
t.keys "p"
t.eq(text(), "xAB", "p: the sibling on the row above")
t.eq(tree(), "○──○──○──●\n      └──○\n")
t.keys "n"
t.eq(text(), "xAC", "n: the sibling on the row below")
t.keys "C-a"
t.eq(text(), "xAC", "C-a: the next sibling, as n")
t.keys "C-e"
t.eq(text(), "xAB", "C-e: the previous sibling, as p")
t.keys "a"
t.eq(text(), "xAC", "a: the sibling below")
t.keys "e"
t.eq(text(), "xAB", "e: the sibling above")
t.keys "a"
t.keys "H"
t.eq(text(), "", "H: the start of C's stem, the root")
t.keys "I"
t.eq(text(), "xA", "I: the end of the stem, where it branches")
t.keys "I"
t.eq(text(), "xAC", "I again: the end of the newest branch")
t.keys "RET"

-- Quit must respect the choice made in the source window, even if the
-- external undo and redo leave the popup's graph looking exactly the same.
local function select_window(name)
  t.lua(([[
    for _, w in ipairs(ned.window.list()) do
      if w.buffer.name == %q then w:select() end
    end
  ]]):format(name))
end
t.keys "C-x u h"
t.eq(text(), "xA")
select_window "u.txt"
t.keys "M-x undo.buffer RET"
t.settle()
t.eq(text(), "x")
t.keys "M-x undo.redo_buffer RET"
t.settle()
t.eq(text(), "xA")
select_window "undo-tree u.txt"
t.keys "q"
t.eq(text(), "xA", "quit keeps the externally chosen state")
