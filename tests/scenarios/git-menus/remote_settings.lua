-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

-- A literal comma belongs to the URL, even when editing a second value.
local t = ned.test
local h = dofile(t.root() .. "/tests/scenarios/git-menus/support/driver.lua")
local git, press = h.git, h.press
local path = "../one,two.git"
git("remote", "set-url", "origin", path)
h.status()
press "M u"
press "RET"
t.eq(git("remote", "get-url", "--all", "origin"), path)
press "C-q"
press "M C u"
h.answer ",../other.git"
t.eq(git("remote", "get-url", "--all", "origin"), path .. "\n../other.git")
press "C-q"

local global = t.file("remote/global", '[includeIf "gitdir:**/demo/.git"]\n path = shared\n')
t.file("remote/shared", '[remote "origin"]\n pushurl = team.git\n')
t.lua(("ned.env.set('GIT_CONFIG_GLOBAL', %q)"):format(global))
t.resize(160, 40)
press "M"
t.ok(h.menu():find("team.git (inherited)", 1, true), h.menu())
press "s"
h.answer "mine.git"
t.eq(git("config", "--local", "--get-all", "remote.origin.pushurl"), "mine.git")
t.eq(git("remote", "get-url", "--push", "--all", "origin"), "team.git\nmine.git")
t.ok(h.menu():find("team.git,mine.git (local mine.git)", 1, true), h.menu())
press "C-q"
t.file("remote/global", "")

press "r"
t.ok(not h.menu():find("pushRemote", 1, true), h.menu())
press "q"
git("config", "branch.main.pushRemote", "origin")
press "r"
t.ok(h.menu():find("p  origin/main", 1, true), h.menu())
press "q"
git("update-ref", "-d", "refs/remotes/origin/main")
press "r"
t.ok(not h.menu():find("pushRemote", 1, true), h.menu())
press "q"

t.lua [[ require("ned.git.menus")["git.remote"].detail = 7 ]]
press "M"
t.ok(not h.menu():find("Unshallow remote", 1, true), h.menu())
press "q"
local ref = "+refs/heads/main:refs/remotes/origin/main"
git("config", "remote.origin.fetch", ref)
press "M-x git.remote_unshallow RET"
press "y"
t.eq(git("config", "remote.origin.fetch"), ref, "a failed fetch leaves the refspec alone")
git("remote", "remove", "origin")
press "M"
t.ok(h.menu():find("Add", 1, true), h.menu())
for _, action in ipairs { "Configure", "Rename", "Remove", "Prune", "Update default branch" } do
  t.ok(not h.menu():find(action, 1, true), h.menu())
end
