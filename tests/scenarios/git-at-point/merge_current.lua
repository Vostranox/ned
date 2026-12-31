-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- A merge from the current branch's row must never offer its namesake tag as the default.
-- ext: git

local t = ned.test
local setup = assert(loadfile(t.root() .. "/tests/data/git/prompt-at-point.lua"))
local g = setup("linear")
local head = g.git("rev-parse", "HEAD")
local tag = g.git("commit-tree", "HEAD^{tree}", "-p", "HEAD", "-m", "Later")
g.git("tag", "main", tag)
g.git("branch", "ff-tip", tag)
g.git("branch", "split-tip", g.git("commit-tree", "HEAD^{tree}", "-p", "HEAD^", "-m", "Other"))
g.command("git.show_refs_head")
g.point("refs: linear", "heads/main")
g.command("git.merge_plain")
g.selected("refs/heads/main")
t.keys "RET"
t.ok(t.git.wait(20000))
t.eq(g.git("rev-parse", "HEAD"), head, "the tag was not merged")

-- A saved fast-forward policy disables both stops before a revision can be accepted.
g.command("git.merge")
t.ok(t.git.wait(20000))
t.keys "- f C-x C-s"
if t.lua("return #ned.menu.args()") > 0 then t.keys "C-g" end
for _, branch in ipairs({ "ff-tip", "split-tip" }) do
  g.point("refs: linear", branch)
  g.command("git.merge")
  t.ok(t.git.wait(20000))
  for _, action in ipairs({ "e", "n" }) do
    t.keys(action)
    t.eq(t.lua("return table.concat(ned.menu.args())"), "--ff-only", "still in Merge on " .. branch)
    t.eq(g.git("rev-parse", "HEAD"), head)
  end
  t.keys "C-g"
end
