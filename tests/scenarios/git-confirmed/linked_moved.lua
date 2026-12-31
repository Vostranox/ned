-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Harvest and upstream updates leave branches checked out in other worktrees alone.
-- ext: git, proc

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
r.git("branch", "-q", "feat")
r.git("worktree", "add", "-q", "../linked", "feat")
local linked = r.top .. "/linked"
local cherry = r.commit("Cherry", { ["c.txt"] = "cherry\n" }, linked)
local head = r.git("rev-parse", "HEAD")
r.open()

r.run "git.cherry_harvest"
r.answer("Harvest cherry", cherry)
r.echoes "feat is checked out in"
r.idle()
t.eq(r.git("rev-parse", "main"), head, "nothing was picked")
t.eq(r.git("rev-parse", "feat"), cherry, "feat keeps its commit")
t.eq(r.git_in(linked, "status", "--porcelain"), "", "and its worktree is as it was")

r.git("worktree", "remove", "../linked")
r.hook("post-commit", "unset GIT_INDEX_FILE; test -d ../linked || git worktree add -q ../linked feat\n")
r.write("m.txt", "main\n")
r.git("add", "m.txt")
r.git("-c", "core.hooksPath=none", "commit", "-q", "-m", "On main")
r.run "git.cherry_harvest"
r.answer("Harvest cherry", cherry)
r.echoes "the commits are on main and still on feat"
r.idle()
t.eq(r.git("log", "-1", "--format=%s", "main"), "Cherry")
t.eq(r.git("rev-parse", "feat"), cherry)
t.eq(r.git_in(linked, "status", "--porcelain"), "")
r.unhook "post-commit"

r.git("clone", "-q", "--bare", ".", "../origin.git")
r.git("remote", "add", "origin", "../origin.git")
r.git("fetch", "-q", "origin")
r.git("branch", "-q", "base", "main~1")
r.git("branch", "-q", "--set-upstream-to=origin/main", "base")
r.git("switch", "-q", "-c", "work", "main")
r.git("branch", "-q", "--set-upstream-to=base", "work")
r.git("worktree", "add", "-q", "../second", "base")
local second = r.top .. "/second"
local before = r.git("rev-parse", "base")
t.lua [[ require("ned.git.menus")["git.pull"].detail = 7 ]]
r.run "git.pull"
r.shows "Pull into work from"
t.ok(not t.buffer("menu"):find("Pull into base from", 1, true), "base is busy in another worktree")
t.keys "C-q"
r.run "git.pull_into_upstream"
r.echoes "base is checked out in"
r.idle()
t.eq(r.git("rev-parse", "base"), before)
t.eq(r.git_in(second, "status", "--porcelain"), "")
local own = r.commit("Only on base", { ["own.txt"] = "own\n" }, second)
r.git("worktree", "remove", "../second")
r.run "git.pull_into_upstream"
r.echoes "failed"
r.idle()
t.eq(r.git("rev-parse", "base"), own, "commits only the local upstream has stay on it")
r.git("branch", "-q", "-f", "base", before)
r.git("update-ref", "-d", "refs/remotes/origin/main")
r.run "git.pull"
r.shows "Pull into base from"
t.keys "U"
r.eventually(function()
  return r.has("origin/main") and r.git("rev-parse", "base") == r.git("rev-parse", "origin/main")
end, "a free upstream moves forward")
