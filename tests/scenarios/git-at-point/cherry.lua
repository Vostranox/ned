-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local g = assert(loadfile(t.root() .. "/tests/data/git/prompt-at-point.lua"))("linear")

local function upstream(rev)
  g.command("git.cherry")
  g.selected("main")
  t.keys "RET"
  g.selected(rev)
  t.keys "C-g"
end

g.command("git.show_refs_head")
g.point("refs: linear", "v1.0")
upstream("v1.0")
g.command("git.log_current")
g.point("log: linear", "Update readme")
local commit = g.git("rev-parse", "HEAD^")
upstream(commit)

-- Pruning leaves the tracking configuration behind.
g.git("remote", "add", "origin", ".")
g.git("update-ref", "refs/remotes/origin/topic", "HEAD")
g.git("branch", "--set-upstream-to=origin/topic", "main")
g.git("update-ref", "-d", "refs/remotes/origin/topic")
t.eq(g.git("for-each-ref", "--format=%(upstream)", "refs/heads/main"), "refs/remotes/origin/topic")
upstream(commit)
g.git("branch", "origin/topic")
upstream(commit)
