-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Pruning a symbolic tracking ref must leave its target alone, even in a batch.
-- ext: git

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
r.git("clone", "-q", "--bare", ".", "../origin.git")
r.git("remote", "add", "origin", "../origin.git")
local past = "refs/remotes/origin/past/"
r.git("config", "--add", "remote.origin.fetch", "+refs/heads/past/*:" .. past .. "*")
r.git("branch", "draft")
r.git("symbolic-ref", past .. "alias", "refs/heads/draft")
r.git("remote", "prune", "origin")
local draft = r.git("rev-parse", "refs/heads/draft")

-- The ordinary ref sorts before the alias in the same update-ref transaction.
r.git("update-ref", past .. "a", "HEAD")
r.git("symbolic-ref", past .. "alias", "refs/heads/draft")
r.git("update-ref", "refs/remotes/origin/main", "HEAD")
r.git("symbolic-ref", past .. "live", "refs/remotes/origin/main")
r.open()
r.run "git.remote_prune_refspecs"
r.answer("Prune refspecs of remote", "origin")
r.shows "and 2 branches?"
t.keys "y"
r.eventually(function() return not r.has(past .. "a") end, "the ordinary ref is pruned")
r.idle()
t.eq(r.git("rev-parse", "refs/heads/draft"), draft, "draft survives as with git remote prune")
t.ok(not r.has(past .. "alias"), "only the alias goes")
t.eq(r.git("symbolic-ref", past .. "live"), "refs/remotes/origin/main", "the live alias survives")
