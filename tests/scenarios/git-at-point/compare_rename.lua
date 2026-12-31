-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git, pointer

local t = ned.test
local g = assert(loadfile(t.root() .. "/tests/data/git/prompt-at-point.lua"))("linear")
local function refocus()
  local frame = t.lua "return ned.frame.current().id"
  t.ext("pointer", "focus", frame, false)
  t.ext("pointer", "focus", frame, true)
end

g.git("mv", "README.md", "guide.md")
t.file(g.dir .. "/guide.md", "# Demo\nmore\nnew\n")
g.git("add", "guide.md")
t.open(g.dir .. "/guide.md")
g.command("git.compare_staged")
g.selected("guide.md")
t.keys "RET"
g.wait(function() return t.buffer("guide.md @ index") == "# Demo\nmore\nnew\n" end, "the staged rename")
t.eq(t.buffer("README.md @ HEAD"), "# Demo\nmore\n", "HEAD uses the original name")
g.command("compare.swap")
g.git("commit", "-qam", "Rename the guide")
refocus()
g.wait(function()
  return t.buffer("guide.md @ HEAD") == "# Demo\nmore\nnew\n" and
    t.buffer("guide.md @ index") == t.buffer("guide.md @ HEAD")
end, "after the commit both swapped panes use the destination")
t.keys "Q"
t.open(g.dir .. "/guide.md")
g.command("git.compare_range")
g.wait(function() return t.screen():find("Compare range or commit", 1, true) end, "the range prompt")
t.type "HEAD^..HEAD"
t.keys "RET"
g.selected("guide.md")
t.keys "RET"
g.wait(function() return t.buffer("guide.md @ HEAD") == "# Demo\nmore\nnew\n" end, "the range")
t.eq(t.buffer("README.md @ HEAD^"), "# Demo\nmore\n", "the range uses both names")
t.keys "Q"
g.command("git.compare_commit")
g.wait(function() return t.screen():find("Show commit", 1, true) end, "the commit prompt")
t.type "HEAD"
t.keys "RET"
g.selected("guide.md")
t.keys "RET"
g.wait(function() return t.buffer("guide.md @ HEAD") == "# Demo\nmore\nnew\n" end, "the renamed file")
t.eq(t.buffer("README.md @ HEAD^"), "# Demo\nmore\n", "the parent uses the original path")
t.keys "Q"

g.git("mv", "guide.md", "manual.md")
t.open(g.dir .. "/manual.md")
g.command("git.compare_worktree")
g.selected("manual.md")
t.keys "RET"
g.wait(function() return t.buffer("guide.md @ HEAD") == "# Demo\nmore\nnew\n" end, "the worktree rename")
g.command("compare.swap")
t.file(g.dir .. "/guide.md", "unrelated\n")
g.git("add", "guide.md")
g.git("commit", "-qm", "Keep the manual and reuse the guide name")
refocus()
g.wait(function() return t.buffer("manual.md @ HEAD") == "# Demo\nmore\nnew\n" end,
  "the worktree comparison follows HEAD even when the old name is reused")
t.eq(t.buffer("manual.md"), "# Demo\nmore\nnew\n")
