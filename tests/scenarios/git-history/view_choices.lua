-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local g = assert(loadfile(t.root() .. "/tests/data/git/prompt-at-point.lua"))("linear")
local function choices(keys)
  t.keys(keys)
  t.settle()
  return t.lua [[return table.concat(ned.menu.args(), " ")]]
end

g.command("git.log_current")
g.point("log: linear", "Initial commit")
local initial = choices("L")
local pending = choices("C-x C-k -F Initial RET")
t.eq(choices("l"), pending, "margin keeps the edited menu open")
t.eq(choices("C-q L"), initial .. " " .. pending, "the log uses the default limit and the chosen filter")
t.keys "g"
t.ok(t.git.wait(20000))
g.point("log: linear", "Initial commit")
t.ok(not t.buffer("log: linear"):find("Add helper", 1, true), "refresh uses the pending filter")

local limit = assert(tonumber(choices("L -g -F -F helper RET"):match("%-%-max%-count=(%d+)")))
t.keys "l C-q +"
t.ok(t.git.wait(20000))
pending = choices("L")
t.ok(pending:find("--graph", 1, true), pending)
t.ok(pending:find("--grep=helper", 1, true), pending)
t.ok(pending:find("--max-count=" .. (limit * 2), 1, true), "untouched limit follows the log")
t.keys "l"
t.open(g.dir .. "/a.txt")
g.command("git.log_trace")
g.point("log: linear", "+line 1")
local trace = choices("L")
t.ok(not trace:find("--graph", 1, true) and not trace:find("--grep=", 1, true), trace)
t.keys "C-g"

t.open(g.dir .. "/a.txt")
t.keys "SPC m f B C-x C-k b"
g.wait(function() return t.lua [[return ned.keymap.lookup("q").cmd == "git.blame_quit"]] end, "blame")
t.ok(t.git.wait(20000))
pending = choices("B C-x C-k -M")
t.eq(choices("w B"), pending, "copy keeps pending blame options")
pending = choices("C-x C-k -w")
t.eq(pending, "")
t.eq(choices("q SPC m f B"), pending, "quit keeps an explicitly empty selection")
t.keys "C-g"
