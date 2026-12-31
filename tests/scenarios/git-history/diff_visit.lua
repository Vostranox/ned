-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local g = dofile(t.root() .. "/tests/data/git/prompt-at-point.lua")
local diff = "diff: demo"
t.keys "SPC m f d"
g.point(diff, "in file a.txt")
t.keys "D F"
g.point(diff, "modified   b.py")
t.ok(not t.buffer(diff):find("in file a.txt", 1, true), t.buffer(diff))

t.keys "d s"
g.point(diff, "Staged changes")
g.point(diff, "modified   b.py")
t.keys "D F"
g.selected("b.py")
t.keys "C-g"
g.point(diff, "b.py |")
t.keys "RET"
g.wait(function()
  return t.lua [[
    local v = ned.view.current()
    return v.buffer:line(v.buffer:line_col(v:selections()[1].head).line):find("modified   b.py", 1, true) ~= nil
  ]]
end, "the stat goes to the staged heading")
t.keys "RET"
g.point("b.py @ index", "return 2")
t.eq(t.buffer("b.py @ index"), g.git("show", ":b.py") .. "\n")
t.keys "SPC m f B"
t.settle()
local menu = t.buffer("menu")
t.ok(menu:find("Blame", 1, true) and not menu:find("Who removed", 1, true), menu)
t.keys "C-g"

g.command("git.status")
g.point("demo", "Add helper")
t.keys "d u"
g.point(diff, "a.txt |")
local staged = g.git("diff", "--cached")
t.lua(("ned.view.current():set_selections({%d})"):format(#t.buffer(diff)))
t.keys "s"
t.ok(t.git.wait(20000))
t.eq(g.git("diff", "--cached"), staged, "the blank row below the patch has no hunk")
g.point(diff, "a.txt |")
t.keys "RET"
g.point("a.txt", "line 3 changed")

g.git("rm", "README.md")
g.command("git.status")
g.point("demo", "Staged changes (2)")
t.keys "M-2"
g.point("demo", "deleted    README.md")
for _, keys in ipairs { "d s", "d -U 1 RET s" } do
  t.keys(keys)
  g.point(diff, "deleted    README.md")
  t.keys "RET"
  local old = "README.md @ " .. g.git("rev-parse", "--short", "HEAD")
  g.point(old, "# Demo")
  t.eq(t.buffer(old), g.git("show", "HEAD:README.md") .. "\n")
  g.command("git.status")
  g.point("demo", "deleted    README.md")
end
