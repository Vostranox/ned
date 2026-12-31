-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Deleting a remote branch must fail if someone pushed a newer commit.
-- ext: git, proc

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
r.git("clone", "-q", "--bare", ".", "../origin.git")
r.git("remote", "add", "origin", "../origin.git")
r.git("push", "-q", "origin", "main:topic")
r.git("fetch", "-q", "origin")
r.git("clone", "-q", "../origin.git", "../other")
local other = r.top .. "/other"
r.git_in(other, "switch", "-q", "topic")
local theirs = r.commit("Pushed meanwhile", { ["a.txt"] = "theirs\n" }, other)
r.open()
local function on_remote() return t.git.git(r.top .. "/origin.git", "rev-parse", "--verify", "-q", "topic").stdout end

r.run "git.branch_delete"
r.answer("Delete branch", "refs/remotes/origin/topic")
r.shows "Delete branch topic on origin?"
r.git_in(other, "push", "-q", "origin", "topic")
t.keys "y"
r.echoes "push failed"
r.idle()
t.eq(on_remote(), theirs .. "\n", "the newer commit is still on the remote")
r.git("fetch", "-q", "origin")
r.idle()
r.run "git.branch_delete"
r.answer("Delete branch", "refs/remotes/origin/topic")
r.shows "Delete branch topic on origin?"
t.keys "y"
r.eventually(function() return on_remote() == "" end, "the branch as fetched goes")
