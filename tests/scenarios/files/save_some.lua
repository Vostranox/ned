-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Saving some buffers asks per file. A universal argument saves them all without prompting.

local t = ned.test
t.scheme "ned-adv360"
local a = t.file("a.txt", "a\n")
local b = t.file("b.txt", "b\n")

local function disk(path)
  local f = io.open(path, "rb"); local text = f:read("a"); f:close()
  return text
end

local function edit(name)
  t.open(name)
  t.keys "t"
  t.type "x"
  t.keys "ESC"
end

edit "a.txt"
edit "b.txt"
t.keys "C-x s"
t.settle()
-- Paths wrap unpredictably, and a wrap at a space drops that space.
local function screen() return (t.screen():gsub("%s", "")) end
t.ok(screen():find("a.txt?(y,n,!,.,q)", 1, true), "a.txt is offered first: " .. t.screen())
t.keys "y"
t.settle()
t.ok(screen():find("b.txt?(y,n,!,.,q)", 1, true), "then b.txt")
t.keys "n"
t.settle()
t.eq(disk(a), "xa\n", "y saved a.txt")
t.eq(disk(b), "b\n", "n skipped b.txt")
t.eq(t.lua "return ned.buffer.get('b.txt').modified", true)

t.keys "C-/ C-x s"
t.settle()
t.eq(disk(b), "xb\n", "the universal argument saves the rest without asking")
t.eq(t.lua "return ned.buffer.get('b.txt').modified", false)

t.keys "C-x s"
t.settle()
t.expect_echo "(No files need saving)"
