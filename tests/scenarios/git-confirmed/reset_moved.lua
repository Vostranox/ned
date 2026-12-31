-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- A reset stops if the branch, target or work to discard changes during confirmation.
-- ext: git, proc

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
local base = r.git("rev-parse", "HEAD")
r.git("tag", "base")
local mine = r.commit("Mine", { ["m.txt"] = "main\n" })
r.git("switch", "-q", "-c", "feature")
local feature = r.commit("Feature", { ["f.txt"] = "feature\n" })
r.open()

local function ask(command)
  r.run(command)
  if command == "git.branch_reset" then r.answer("Reset branch", "feature") end
  r.answer("eset feature to", "base")
end

for _, command in ipairs { "git.branch_reset", "git.reset_hard", "git.reset_keep" } do
  ask(command)
  r.shows "dropping 2 commits"
  r.git("switch", "-q", "main")
  t.keys "y"
  r.echoes "feature is no longer checked out"
  r.idle()
  t.eq(r.git("rev-parse", "main"), mine, command .. " leaves the other branch alone")
  t.eq(r.git("rev-parse", "feature"), feature)
  t.eq(r.read("m.txt"), "main\n")
  r.git("switch", "-q", "feature")

  ask(command)
  r.shows "dropping 2 commits"
  local newer = r.commit("Made meanwhile", { ["f.txt"] = command .. "\n" })
  t.keys "y"
  r.echoes "feature changed meanwhile"
  r.idle()
  t.eq(r.git("rev-parse", "feature"), newer, command .. " keeps the new commit")
  r.git("reset", "-q", "--hard", feature)

  ask(command)
  r.shows "dropping 2 commits"
  r.git("tag", "-f", "base", mine)
  t.keys "y"
  r.echoes "base changed meanwhile"
  r.idle()
  t.eq(r.git("rev-parse", "feature"), feature)
  r.git("tag", "-f", "base", base)
end

for _, command in ipairs { "git.reset_mixed", "git.reset_soft" } do
  r.run(command)
  r.shows "eset feature to"
  r.git("switch", "-q", "main")
  t.type "base"
  t.keys "RET"
  r.echoes "feature is no longer checked out"
  r.idle()
  t.eq(r.git("rev-parse", "main"), mine, command)
  r.git("switch", "-q", "feature")
end

r.write("a.txt", "changed\n")
ask "git.reset_hard"
r.shows "discarding uncommitted changes in 1 file"
r.write("b.txt", "changed later\n")
t.keys "y"
r.echoes "changed meanwhile"
r.idle()
t.eq(r.read("a.txt"), "changed\n")
t.eq(r.read("b.txt"), "changed later\n")
ask "git.reset_hard"
r.shows "discarding uncommitted changes in 2 files"
r.write("a.txt", "changed once more\n")
t.keys "y"
r.echoes "changed meanwhile"
r.idle()
t.eq(r.read("a.txt"), "changed once more\n")
ask "git.reset_hard"
r.shows "discarding uncommitted changes in 2 files"
t.keys "y"
r.eventually(function() return r.git("rev-parse", "feature") == base end, "an unchanged question resets")
t.eq(r.git("status", "--porcelain"), "")

r.git("update-index", "--assume-unchanged", "a.txt")
r.write("a.txt", "local config\n")
r.run "git.reset_hard"
r.answer("Hard reset feature to", "HEAD")
r.shows "discarding uncommitted changes in 1 file"
r.write("a.txt", "new local config\n")
t.keys "y"
r.echoes "changed meanwhile"
r.idle()
t.eq(r.read("a.txt"), "new local config\n")
