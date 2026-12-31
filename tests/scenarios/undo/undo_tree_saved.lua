-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Visit the saved states in order, then save an earlier state from the tree.

local t = ned.test
t.scheme "ned-adv360"
t.file("u.txt", "")
t.open "u.txt"

local function text()
  return t.buffer("u.txt")
end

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
append "D\n"
save()
append "E\n"

t.keys "C-x u"
t.keys "l"
t.eq(text(), "x\nA\nB\nC\nD\n", "l: the last saved state")
t.keys "l"
t.eq(text(), "x\nA\nB\n", "l again: the one saved before")
t.keys "l"
t.eq(text(), "", "then the loaded state")
t.keys "l"
t.eq(text(), "", "no older saved state")
t.keys "r"
t.eq(text(), "x\nA\nB\n", "r: the next saved state")
t.keys "r"
t.eq(text(), "x\nA\nB\nC\nD\n")
t.keys "r"
t.eq(text(), "x\nA\nB\nC\nD\n", "no newer saved state")

t.keys "RET"
append "F\n"
t.keys "C-x u"
t.keys "h h"
t.eq(text(), "x\nA\nB\nC\n")
save()
t.eq(t.lua [[ return ned.buffer.get("u.txt").modified ]], false, "the state shown is saved")
t.keys "i"
t.keys "q"
t.eq(text(), "x\nA\nB\nC\nD\nF\n", "quitting goes back to the state the view opened in")

-- Give the two same-size versions distinct modification times.
local old = t.file("old.txt", "one\n")
t.touch(old, 1577966400)
t.open "old.txt"
t.ok(t.ext("watch", "wait_idle"), "the file is watched")
t.settle()
local f = assert(io.open(old, "wb"))
f:write "two\n"
f:close()
t.touch(old, 1609502400)
t.ext("watch", "inject", old, "modified")
t.ok(t.ext("watch", "wait_idle"), "the hub passed the change on")
t.advance(400)
t.settle()
t.expect_text("old.txt", "two\n")
append "three\n"
t.keys "C-x u l"
t.eq(t.buffer "old.txt", "two\n", "l: the state the file was reloaded in")
t.keys "l"
t.eq(t.buffer "old.txt", "one\n", "l again: the state it was loaded in")
t.keys "q"
