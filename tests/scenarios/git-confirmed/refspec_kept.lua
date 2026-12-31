-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Keep Git's short source names and exclusions when pruning or restoring the default.
-- ext: git

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
r.git("branch", "private/draft")
r.git("clone", "-q", "--bare", ".", "../origin.git")
r.git("remote", "add", "origin", "../origin.git")
local key, skip = "remote.origin.fetch", "^refs/heads/private/*"
local live = "+main:refs/remotes/origin/backup"
local stale = "+refs/heads/past/*:refs/remotes/origin/*"
r.git("config", "--replace-all", key, live)
r.git("config", "--add", key, skip)
r.git("fetch", "-q", "origin")
local backup = r.git("rev-parse", "refs/remotes/origin/backup")
local later = r.commit("Later", { ["a.txt"] = "later\n" })

local function specs() return r.git("config", "--get-all", key) end
local function prune()
  r.run "git.remote_prune_refspecs"
  r.answer("Prune refspecs of remote", "origin")
end

local before = specs()
r.git("config", "--add", key, stale)
r.git("update-ref", "refs/remotes/origin/gone", "HEAD")
r.open()
prune()
r.shows("Prune stale refspec " .. stale .. " and branch refs/remotes/origin/gone?")
-- The protected ref can move without changing what the user agreed to delete.
r.git("update-ref", "refs/remotes/origin/backup", later, backup)
t.keys "y"
r.eventually(function() return specs() == before and not r.has("origin/gone") end, "the stale branch goes")
r.idle()
t.eq(r.git("rev-parse", "refs/remotes/origin/backup"), later, "the branch keeps its new tip")

r.git("config", "--fixed-value", "--replace-all", key, stale, live)
prune()
r.shows "use [d]efault and keep exclusions"
t.keys "d"
r.eventually(function() return specs() == "+refs/heads/*:refs/remotes/origin/*\n" .. skip end,
  "the default replaces only the stale mapping")
r.idle()
r.git("fetch", "-q", "origin")
t.ok(r.has("origin/main") and not r.has("origin/private/draft"), "Git still applies the exclusion")
