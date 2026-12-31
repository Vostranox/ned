-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
t.lua [[ ned.opt.git.gutter = false; ned.opt.git.diff_text = "git" ]]
local g = assert(loadfile(t.root() .. "/tests/data/git/prompt-at-point.lua"))("linear")

local function previous()
  g.command("git.blob_previous")
  g.wait(function() return t.lua "return ned.buffer.current():text()" == "# Demo\n" end,
    "the version before Update readme")
end

local function visit(range, line)
  g.command("git.diff_range")
  g.wait(function() return t.screen():find("Diff for range", 1, true) end, "the range prompt")
  t.type(range)
  t.keys "RET"
  g.point("diff: linear", "Changes in " .. range)
  g.point("diff: linear", line)
  t.keys "RET"
end

-- main moves between choosing the tree and opening the file.
t.open(g.dir .. "/README.md")
g.command("git.find_file")
g.selected("main")
t.keys "RET"
g.selected("README.md")
t.file(g.dir .. "/README.md", "# Demo\nthird\n")
g.git("commit", "-qm", "Third", "--", "README.md")
t.keys "RET"
g.point("README.md @ main", "more")
g.command("git.checkout")
g.selected("main")
t.keys "C-g"
g.command("git.find_file")
g.selected("main")
t.keys "C-g"
previous()

-- A diff can reuse the named buffer. Even a repeat visit must remember the displayed commit.
visit("HEAD~1..main", "+third")
g.point("README.md @ main", "third")
visit("HEAD~1..main", "+third")
g.point("README.md @ main", "third")
t.file(g.dir .. "/README.md", "# Demo\nfourth\n")
g.git("commit", "-qm", "Fourth", "--", "README.md")
g.command("git.blob_previous")
local before = g.git("rev-parse", "--short", "HEAD~3")
g.point("README.md @ " .. before, "more")

-- The merge base has its own name even with the same commit's history buffer open.
visit("HEAD~3...HEAD", "-more")
g.point("README.md @ merge-base HEAD~3 HEAD", "more")
previous()

-- The first commit has only additions and an empty left side.
g.command("git.status_dwim")
g.point("linear", "Initial commit")
g.command("git.diff_dwim")
g.point("diff: linear", "+# Demo")
t.open(g.dir .. "/README.md")
g.command("git.compare_commit")
g.wait(function() return t.screen():find("Show commit", 1, true) end, "the commit prompt")
t.type "HEAD~4"
t.keys "RET"
g.selected("README.md")
g.git("commit", "--allow-empty", "-qm", "Fifth")
t.keys "RET"
g.wait(function() return t.lua "return ned.buffer.current().name" == "README.md @ HEAD~4" end, "the comparison")
t.eq(t.buffer("README.md @ empty"), "", "no file before the first commit")
t.eq(t.buffer("README.md @ HEAD~4"), "# Demo\n", "the root picked before HEAD moved")
