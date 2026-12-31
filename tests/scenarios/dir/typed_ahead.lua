-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: watch

local t = ned.test
t.scheme "emacs"

local function copied(file, contents)
  t.settle()
  local f = assert(io.open(file, "rb"), t.screen())
  t.eq(f:read("a"), contents)
  f:close()
end

local alpha = t.file("docs/alpha.txt", "alpha\n")
local beta = t.file("docs/beta.txt", "beta\n")
local dir = beta:match("^(.*)/")
t.open(alpha)
t.settle()
t.keys "C-x C-j"
t.settle()
t.keys "/ alpha RET"
t.settle()
t.open(beta)
t.settle()
t.keys "C-x C-j C-,"
copied(dir .. "/beta_copy.txt", "beta\n")

t.open(beta)
t.settle()
t.type "updated "
t.keys "C-x C-w today.txt RET C-x C-j C-,"
copied(dir .. "/today_copy.txt", "updated beta\n")

local hidden = t.file("filtered/a.txt", "hidden\n")
local current = t.file("filtered/beta.txt", "current\n")
local visible = t.file("filtered/c.log", "visible\n")
t.open(hidden)
t.settle()
t.keys "C-x C-j"
t.settle()
t.keys "m n m / log RET"
t.settle()
t.eq(#t.lua "return ned.dir.marked()", 1)
t.open(current)
t.settle()
t.keys "C-x C-j C-,"
copied(visible:gsub("c%.log$", "c_copy.log"), "visible\n")
t.ok(not io.open(hidden:gsub("a%.txt$", "a_copy.txt"), "rb"), "a hidden mark must stay excluded")
t.ok(not io.open(current:gsub("beta%.txt$", "beta_copy.txt"), "rb"), "visible marks still take priority")
local listing = t.lua [[ local b = ned.buffer.current() return b:text(0, b:len()) ]]
t.ok(listing:find(" beta.txt\n", 1, true) and not listing:find(" a.txt\n", 1, true), listing)

local inside = t.file("tree/set/inside.txt", "inner\n")
t.file("tree/outside.txt", "outer\n")
t.open(inside:match("^(.*)/set/inside%.txt$"))
t.settle()
t.keys "TAB n C-,"
copied(inside:gsub("inside%.txt$", "inside_copy.txt"), "inner\n")
