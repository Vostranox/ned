-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Fetch the mapped ref, even with a same-named tag, a leading plus or a custom namespace.
-- ext: git

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
r.git("tag", "topic")
r.commit("Topic", { ["a.txt"] = "topic\n" })
r.git("branch", "topic")
r.commit("Plus", { ["a.txt"] = "plus\n" })
r.git("branch", "+topic")
r.git("clone", "-q", "--bare", ".", "../origin.git")
r.git("-C", "../origin.git", "update-ref", "refs/pull/42/head", "refs/heads/topic")
r.git("remote", "add", "origin", "../origin.git")
r.git("config", "--add", "remote.origin.fetch", "+refs/pull/*:refs/remotes/origin/pull/*")
r.open()

local function fetch(name)
  r.run "git.fetch_branch"
  r.answer("Fetch from remote", "origin")
  r.answer("Fetch branch from origin", name)
  r.idle()
end

-- Neither branch has a tracking ref yet.
for _, name in ipairs { "topic", "+topic" } do
  fetch(name)
  t.eq(r.git("rev-parse", "FETCH_HEAD"), r.git("rev-parse", "refs/heads/" .. name))
end
r.git("branch", "saved")
local saved = r.git("rev-parse", "saved")
fetch("+refs/heads/topic:refs/heads/saved")
t.eq(r.git("rev-parse", "saved"), saved, "a branch answer cannot force a local update")

local function check(name, source)
  r.git("fetch", "-q", "origin", source)
  t.ok(r.has("refs/remotes/origin/" .. name), "Git created the tracking ref for " .. source)
  local expected = assert(r.read(".git/FETCH_HEAD"))
  r.git("fetch", "-q", "origin", "refs/tags/topic")
  t.ok(r.read(".git/FETCH_HEAD") ~= expected, "the tag gives a different FETCH_HEAD")
  fetch(name)
  r.eventually(function() return r.read(".git/FETCH_HEAD") == expected end, "fetched branch " .. name)
end

check("topic", "refs/heads/topic")
check("+topic", "refs/heads/+topic")
check("pull/42/head", "refs/pull/42/head")
