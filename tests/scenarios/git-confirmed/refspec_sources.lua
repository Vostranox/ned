-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Git accepts an empty source for HEAD, a pinned object and Unicode spaces in ref names.
-- ext: git

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
local release = "release　1" -- U+3000
r.git("branch", release)
r.git("clone", "-q", "--bare", ".", "../origin.git")
r.git("remote", "add", "origin", "../origin.git")
local key, prefix = "remote.origin.fetch", "refs/remotes/origin/"
r.git("config", "--replace-all", key, "+main:" .. prefix .. "main")
r.git("config", "--add", key, ":" .. prefix .. "default")
r.git("config", "--add", key, r.git("rev-parse", "main") .. ":" .. prefix .. "pinned")
r.git("config", "--add", key, "+" .. release .. ":" .. prefix .. "release")
-- Keep the automatic origin/HEAD alias out of the stale wildcard's destinations.
r.git("-c", "remote.origin.followRemoteHEAD=never", "fetch", "-q", "origin")
local function specs() return r.git("config", "--get-all", key) end
local function tips()
  return r.git("rev-parse", prefix .. "default", prefix .. "pinned", prefix .. "release")
end
local before, fetched = specs(), tips()
r.git("config", "--add", key, "+refs/heads/past/*:" .. prefix .. "*")
r.open()
r.run "git.remote_prune_refspecs"
r.answer("Prune refspecs of remote", "origin")
r.shows "and 0 branches?"
t.keys "y"
r.eventually(function() return specs() == before end, "all working fetch rules survive")
r.idle()
t.eq(tips(), fetched, "all three refs still have the tips fetched by Git")
