-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- ext: git
-- Deleting a local branch named origin/topic preserves the remote branch and its tracking ref.

local t = ned.test
local g = dofile(t.root() .. "/tests/data/git/prompt-at-point.lua")
g.git("branch", "origin/topic", "HEAD")
g.git("push", "-q", "origin", "HEAD~1:refs/heads/topic")
local remote_oid = g.git("rev-parse", "refs/remotes/origin/topic")
local local_oid = g.git("rev-parse", "refs/heads/origin/topic")
g.command("git.show_refs_head")
t.record_screens()
g.point("refs: demo", "remotes/origin/topic")
g.command("git.branch_checkout")
g.selected("refs/remotes/origin/topic")
t.keys "RET"
g.wait(function() return g.git("symbolic-ref", "HEAD") == "refs/heads/topic" end,
  "Created topic from the remote branch")
t.eq(g.git("rev-parse", "HEAD"), remote_oid)
t.eq(g.git("rev-parse", "--symbolic-full-name", "@{upstream}"), "refs/remotes/origin/topic")
g.point("refs: demo", "heads/origin/topic")
g.command("git.branch_checkout")
g.selected("refs/heads/origin/topic")
t.keys "RET"
g.wait(function() return g.git("symbolic-ref", "HEAD") == "refs/heads/origin/topic" end,
  "Switched to the local branch")
t.eq(g.git("rev-parse", "HEAD"), local_oid)
g.point("refs: demo", "remotes/origin/topic")
g.command("git.checkout")
g.selected("refs/remotes/origin/topic")
t.keys "RET"
g.wait(function() return g.git("rev-parse", "--abbrev-ref", "HEAD") == "HEAD" end, "Detached at the remote ref")
t.eq(g.git("rev-parse", "HEAD"), remote_oid)
g.point("refs: demo", "heads/origin/topic")
g.command("git.checkout")
g.selected("refs/heads/origin/topic")
t.type "main"
g.selected("main")
t.keys "RET"
g.wait(function() return g.git("rev-parse", "--abbrev-ref", "HEAD") == "main" end, "Returned to main")
-- Git disambiguates the local branch's displayed name as heads/origin/topic.
g.point("refs: demo", "heads/origin/topic")
g.command("git.branch_delete")
g.selected("refs/heads/origin/topic")
t.type "refs/remotes/origin/topic"
g.selected("refs/remotes/origin/topic")
t.keys "C-g"
g.command("git.branch_delete")
g.selected("refs/heads/origin/topic")
t.keys "RET"
g.wait(function() return t.git.git(g.dir, "show-ref", "--verify", "--quiet", "refs/heads/origin/topic").code == 1 end,
  "Deleted the local branch")
t.eq(g.git("rev-parse", "refs/remotes/origin/topic"), remote_oid)
t.eq(g.git("ls-remote", "origin", "refs/heads/topic"), remote_oid .. "\trefs/heads/topic", "The remote branch survived")
local screens = table.concat(t.screens(), "\n")
t.ok(screens:find("refs/heads/origin/topic", 1, true) and screens:find("refs/remotes/origin/topic", 1, true),
  "Both refs appeared under their own names")
