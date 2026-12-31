-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local h = dofile(t.root() .. "/tests/scenarios/git-menus/support/driver.lua")
local git, press = h.git, h.press
h.status()

local key, single = "remote.origin.fetch", "+refs/heads/main:refs/remotes/origin/main"
git("config", key, single)
press "M-x git.remote_unshallow RET"
press "y"
t.ok(tostring(t.echo()):find("complete repository", 1, true), tostring(t.echo()))
t.eq(git("config", key), single)
git("config", key, "+refs/heads/*:refs/remotes/origin/*")

git("remote", "set-head", "origin", "main")
git("remote", "rename", "origin", "fork")
git("tag", "main")
git("-C", "../origin.git", "branch", "-m", "main", "trunk")
local before = git("rev-parse", "fork/main")
for _, keypress in ipairs({ "C-g", "n" }) do
  press "M"
  press "d u"
  t.ok(t.screen():find("Do the same locally", 1, true), t.screen())
  press(keypress)
  t.eq(git("symbolic-ref", "refs/remotes/fork/HEAD"), "refs/remotes/fork/main")
  t.eq(git("rev-parse", "fork/main"), before)
end
press "M"
press "d u"
press "y"
h.eventually(function() return git("branch", "--show-current") == "trunk" end, "the rename is retryable")
t.eq(git("symbolic-ref", "refs/remotes/fork/HEAD"), "refs/remotes/fork/trunk")
t.eq(git("rev-parse", "refs/tags/main"), git("rev-parse", "refs/heads/trunk"))
