-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local h = dofile(t.root() .. "/tests/scenarios/git-menus/support/driver.lua")
local git, press = h.git, h.press
local name = "public\u{a0}private"
local origin = "../origin.git"
for _, branch in ipairs({ "public", "private", name }) do
  git("branch", branch)
  git("-C", origin, "branch", branch)
end
h.status()
press "f"
press "r"
press "RET"
h.answer(name)
local function listed(repo, prefix)
  return git("-C", repo, "for-each-ref", "--format=%(refname)", prefix .. "public*", prefix .. "private")
end
t.eq(listed(".", "refs/remotes/origin/"), "refs/remotes/origin/" .. name)
git("-C", origin, "branch", "-D", "public", "private", name)
press "P"
press "r"
press "RET"
h.answer(name)
t.eq(listed(origin, "refs/heads/"), "refs/heads/" .. name)
