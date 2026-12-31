-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local g = assert(loadfile(t.root() .. "/tests/data/git/prompt-at-point.lua"))("linear")
t.resize(145, 40)
local old = "top\nA\nB\nC\nD\nE\nF\nG\nH\noriginal\nlast\n"
local new = old:gsub("original", "target")
t.file(g.dir .. "/old", old)
g.git("add", "old")
g.git("commit", "-qm", "before")
g.git("mv", "old", "renamed")
t.file(g.dir .. "/renamed", new)
g.git("add", "renamed")
t.file(g.dir .. "/renamed", "one\ntwo\nthree\n" .. new)
g.git("rm", "--cached", "a.txt")
local function visit(row, file, line)
  g.command("git.status_dwim")
  g.point("linear", "Staged changes")
  t.keys "M-4"
  g.point("linear", row)
  t.keys "C-RET"
  t.ok(t.git.wait(20000))
  t.eq(t.lua("return ned.buffer.current().name"), file)
  t.eq(t.lua("return ned.buffer.current():line_col(ned.view.current():selections()[1].head).line"), line)
end
visit("+target", "renamed", 13)
visit("-original", "renamed", 13)
visit("-line 30", "a.txt", 30)
