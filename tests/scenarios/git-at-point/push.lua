-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local g = dofile(t.root() .. "/tests/data/git/prompt-at-point.lua")
g.git("branch", "shared")
g.git("tag", "shared", "HEAD^")
g.git("config", "remote.origin.fetch", "+refs/heads/topic:refs/remotes/origin/alias")
for _, branch in ipairs { "alias", "tag-row", "release/v1" } do
  g.git("update-ref", "refs/remotes/origin/" .. branch, "HEAD")
end
g.command("git.show_refs_head")
g.point("refs: demo", "tags/shared")
g.command("git.push_other")
g.selected("refs/tags/shared")
t.keys "C-g"

local function push_selected(branch)
  g.point("refs: demo", "origin/" .. branch)
  g.command("git.push_elsewhere")
  g.selected("origin/" .. branch)
  t.keys "RET"
  t.ok(t.git.wait(20000))
end
push_selected("alias")
t.eq(g.git("-C", "../origin.git", "rev-parse", "refs/heads/topic"), g.git("rev-parse", "HEAD"))
t.eq(g.git("-C", "../origin.git", "for-each-ref", "refs/heads/alias"), "")

local base = g.git("rev-parse", "HEAD^")
g.git("-C", "../origin.git", "update-ref", "refs/heads/topic", base)
g.point("refs: demo", "origin/alias")
g.command("git.push_elsewhere")
g.selected("origin/alias")
t.type "origin/alias"
t.keys "M-RET"
t.ok(t.git.wait(20000))
t.eq(g.git("-C", "../origin.git", "rev-parse", "refs/heads/alias"), g.git("rev-parse", "HEAD"))
t.eq(g.git("-C", "../origin.git", "rev-parse", "refs/heads/topic"), base, "literal input bypasses the alias")

g.git("config", "--add", "remote.origin.fetch", "+refs/tags/release:refs/remotes/origin/tag-row")
push_selected("tag-row")
t.eq(g.git("-C", "../origin.git", "rev-parse", "refs/heads/tag-row"), g.git("rev-parse", "HEAD"))
t.eq(g.git("-C", "../origin.git", "for-each-ref", "refs/tags/release"), "")

g.git("config", "--add", "remote.origin.fetch", "+refs/heads/*:refs/remotes/origin/*")
g.git("config", "--add", "remote.origin.fetch", "+refs/heads/past/*:refs/remotes/origin/release/*")
push_selected("release/v1")
t.eq(g.git("-C", "../origin.git", "rev-parse", "refs/heads/release/v1"), g.git("rev-parse", "HEAD"))
t.eq(g.git("-C", "../origin.git", "for-each-ref", "refs/heads/past/v1"), "")
