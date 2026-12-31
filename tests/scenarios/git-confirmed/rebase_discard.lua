-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
r.git("switch", "-q", "-c", "topic")
local topic = r.commit("Topic", { ["a.txt"] = "topic\n", ["b.txt"] = "automatic\n" })
r.git("switch", "-q", "main")
local main = r.commit("Main", { ["a.txt"] = "main\n" })
t.eq(t.git.git(r.dir, "rebase", "main", "topic").code, 1)
r.git("update-ref", "-d", "AUTO_MERGE")
local conflict = r.read("a.txt")
r.open()

-- Only a.txt is unresolved. Both versions of b.txt can still be checked.
r.write("b.txt", "my edit\n")
for _, staged in ipairs { false, true } do
  if staged then r.git("add", "b.txt") end
  local index = r.git("ls-files", "--stage")
  for _, action in ipairs { "skip", "abort" } do
    r.run("git.rebase_" .. action)
    r.echoes 'would discard changes in "b.txt"'
    r.idle()
    t.eq(r.git("rev-parse", "REBASE_HEAD"), topic)
    t.eq(r.git("ls-files", "--stage"), index)
    t.eq(r.read("b.txt"), "my edit\n")
    t.eq(r.read("a.txt"), conflict)
  end
end
r.git("restore", "--source", topic, "--staged", "--worktree", "b.txt")
-- Without AUTO_MERGE, editing a conflict leaves the same unmerged index entries.
local stages = r.git("ls-files", "--unmerged")
t.ok(stages ~= "")
r.write("a.txt", "handwritten resolution\n")
r.run "git.rebase_skip"
r.shows '"a.txt" — Skip and discard changes?'
t.keys "n"
r.idle()
t.eq(r.git("rev-parse", "REBASE_HEAD"), topic)
t.eq(r.git("ls-files", "--unmerged"), stages)
t.eq(r.read("a.txt"), "handwritten resolution\n")
r.write("a.txt", conflict)
r.run "git.rebase_skip"
r.shows '"a.txt" — Skip and discard changes?'
t.keys "y"
r.idle()
t.eq(r.git("rev-parse", "HEAD"), main)
t.eq(r.git("status", "--porcelain"), "")
t.eq(r.read("b.txt"), "b\n")

-- While splitting the tip, Skip resets to the parent, Abort to the original tip.
local tip = r.commit("Split", { ["a.txt"] = "split\n", added = "added\n" })
local editor = ([[sequence.editor=edit() { printf 'edit %s\n' > "$1"; }; edit]]):format(tip)
r.git("-c", editor, "rebase", "-i", main)
r.git("reset", "--soft", "HEAD^")
r.run "git.rebase_skip"
r.echoes 'would discard changes in "a.txt"'
r.idle()
t.eq(r.git("rev-parse", "HEAD"), main)
t.eq(r.git("write-tree"), r.git("rev-parse", tip .. "^{tree}"))
r.run "git.rebase_abort"
r.idle()
t.eq(r.git("symbolic-ref", "--short", "HEAD"), "topic")
t.eq(r.git("rev-parse", "HEAD"), tip)
t.eq(r.git("status", "--porcelain"), "")
t.eq(r.read("a.txt"), "split\n")
t.eq(r.read("added"), "added\n")
