-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local h = dofile(t.root() .. "/tests/scenarios/git-menus/support/driver.lua")
local git, press = h.git, h.press
local head = "refs/remotes/origin/HEAD"
git("remote", "set-head", "origin", "main")
git("branch", "-m", "main", "topic")
git("branch", "-t", "follows", "topic")
h.status()
press "b"
press "B"
t.ok(t.screen():find("Name of upstream branches", 1, true), t.screen())
h.answer "topic"
t.eq(git("branch", "--show-current"), "topic", "the question only replaces upstreams")
t.eq(git("rev-parse", "--abbrev-ref", "follows@{upstream}"), "origin/main")

git("push", "-q", "origin", "topic:refs/heads/topic")
git("branch", "origin/topic", "topic")
git("branch", "--track", "local-follower", "refs/heads/origin/topic")
git("branch", "--set-upstream-to=refs/remotes/origin/topic", "follows")
press "b"
press "B"
h.answer "origin/topic"
t.eq(git("for-each-ref", "--format=%(upstream)", "refs/heads/follows"), "refs/remotes/origin/main")
t.eq(git("for-each-ref", "--format=%(upstream)", "refs/heads/local-follower"), "refs/heads/origin/topic")
t.eq(git("branch", "--show-current"), "topic")

git("branch", "-m", "topic", "main")
git("tag", "main", "feature/x")
git("-C", "../origin.git", "branch", "-m", "main", "trunk")
git("-C", "../origin.git", "symbolic-ref", "HEAD", "refs/heads/trunk")
for _, answer in ipairs { "n", "y" } do
  press "b"
  press "B"
  t.ok(t.screen():find("Do the same locally?", 1, true), t.screen())
  press(answer)
  local name = answer == "n" and "main" or "trunk"
  t.eq(git("symbolic-ref", head), "refs/remotes/origin/" .. name)
  t.eq(git("branch", "--show-current"), name)
  t.eq(git("rev-parse", "--abbrev-ref", "follows@{upstream}"), "origin/" .. name)
end
