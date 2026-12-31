-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- A stale destination can match unpushed work, a tag or another remote's tracking ref.
-- ext: git

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
r.git("clone", "-q", "--bare", ".", "../origin.git")
r.git("remote", "add", "origin", "../origin.git")
-- Some Git versions refuse nested names in remote add. Model an existing remote.
local team = "+refs/heads/*:refs/remotes/origin/team/*"
r.git("config", "remote.origin/team.url", "../origin.git")
r.git("config", "remote.origin/team.fetch", team)
r.git("fetch", "-q", "../origin.git", team)
for _, name in ipairs { "a", "b" } do
  r.git("switch", "-q", "-c", "archive/" .. name, "main")
  r.commit(name, { ["a.txt"] = "unpublished " .. name .. "\n" })
end
r.git("tag", "archive/local")

local key, live = "remote.origin.fetch", "+main:refs/remotes/origin/main"
r.git("config", "--replace-all", key, live)
local function refs()
  return r.git("for-each-ref", "--format=%(refname) %(objectname)", "refs/heads", "refs/tags", "refs/remotes")
end
local before = refs()
for _, dest in ipairs { "heads/archive", "tags/archive", "remotes/origin/team" } do
  r.git("config", "--add", key, "+refs/heads/archive/*:refs/" .. dest .. "/*")
end
r.open()
r.run "git.remote_prune_refspecs"
r.answer("Prune refspecs of remote", "origin")
r.shows "Prune 3 stale refspecs and 0 branches?"
t.keys "y"
r.eventually(function() return r.git("config", "--get-all", key) == live end, "only stale rules go")
r.idle()
t.eq(refs(), before, "all ref names and tips match Git before removing the rules")
