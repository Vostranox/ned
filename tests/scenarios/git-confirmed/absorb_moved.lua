-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Absorbing a branch ignores same-named tags and deletes only the tip that was merged.
-- ext: git, proc

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
local base = r.git("rev-parse", "HEAD")
local function topic(name)
  r.git("switch", "-q", "-c", name, base)
  local commit = r.commit("On " .. name, { [name .. ".txt"] = name .. "\n" })
  r.git("switch", "-q", "main")
  return commit
end
local one = topic "one"
r.git("tag", "one", base)
topic "two"
topic "three"
r.git("branch", "-q", "--set-upstream-to=main", "three")
r.commit("On main", { ["m.txt"] = "main\n" })
r.open()

local function contains(commit)
  return t.git.git(r.dir, "merge-base", "--is-ancestor", commit, "main").code == 0
end

r.run "git.merge_absorb"
r.answer("Absorb branch", "one")
r.eventually(function() return not r.has "refs/heads/one" end, "the branch is absorbed")
r.idle()
t.ok(contains(one), "its commit was merged first")
t.eq(r.git("rev-parse", "refs/tags/one"), base)

local two = r.git("rev-parse", "two")
r.hook("post-merge", [[
new=$(git commit-tree -p two -m 'Made meanwhile' 'two^{tree}') && git update-ref refs/heads/two "$new"
]])
r.run "git.merge_absorb"
r.answer("Absorb branch", "two")
r.echoes "two changed meanwhile"
r.idle()
t.ok(contains(two), "the commit chosen was merged")
t.eq(r.git("log", "-1", "--format=%s", "main"), "Merge branch 'two'", "under its short name")
t.eq(r.git("log", "-1", "--format=%s", "two"), "Made meanwhile", "the branch and its new commit stay")

r.hook("post-merge", [[
new=$(git commit-tree -p three -m 'Made meanwhile' 'three^{tree}') && git update-ref refs/heads/three "$new"
]])
r.git("switch", "-q", "three")
r.run "git.merge_dissolve"
r.answer("Merge `three' into", "main")
r.echoes "three changed meanwhile"
r.idle()
t.eq(r.git("log", "-1", "--format=%s", "three"), "Made meanwhile")
r.unhook "post-merge"

r.git("branch", "-q", "-f", "release", base)
r.git("branch", "-q", "-f", "scratch", base)
r.git("switch", "-q", "main")
local main = r.git("rev-parse", "main")
local function dissolve()
  r.run "git.merge_dissolve"
  r.answer("Merge `main' into", "release")
  r.shows "Do you really want to merge `main' into another branch?"
end
dissolve()
r.git("switch", "-q", "scratch")
t.keys "y"
r.echoes "is no longer checked out"
r.idle()
t.eq(r.git("rev-parse", "main"), main, "main is still there")
t.eq(r.git("rev-parse", "release"), base)
t.eq(r.git("rev-parse", "scratch"), base, "the branch checked out meanwhile got no merge")
r.git("switch", "-q", "main")
dissolve()
t.keys "n"
r.idle()
t.eq(r.git("branch", "--show-current"), "main", "`n` leaves main checked out")

r.hook("post-merge", [[
git update-ref refs/heads/other refs/heads/release && git symbolic-ref HEAD refs/heads/other
git update-ref refs/heads/release refs/heads/scratch
]])
dissolve()
t.keys "y"
r.echoes "main is not merged into release"
r.idle()
t.eq(r.git("rev-parse", "main"), main, "main goes only once release has its commits")
r.unhook "post-merge"
