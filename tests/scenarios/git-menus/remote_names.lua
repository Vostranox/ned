-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local h = dofile(t.root() .. "/tests/scenarios/git-menus/support/driver.lua")
local git, press, answer = h.git, h.press, h.answer
t.lua [[ require("ned.git.menus")["git.push"].detail = 7 ]]
git("tag", "--delete", "v1.0")
git("config", "remote.pushDefault", "origin")
h.status()
press "P"
t.ok(not h.menu():find("a tag", 1, true), h.menu())
t.ok(not h.menu():find("a note ref", 1, true), h.menu())
press "- o"
t.type "  leading ,trailing  "
press "M-RET"
t.eq(t.lua [[ return table.concat(ned.menu.args(), "|") ]], "--push-option=  leading |--push-option=trailing  ")
press "C-q"

local branch = "refs/heads/unpublished"
local note = "refs/notes/" .. branch
git("branch", "unpublished")
git("notes", "--ref=" .. note, "add", "-m", "example")
press "g"
press "P n"
answer(branch)
t.eq(git("-C", "../origin.git", "rev-parse", note), git("rev-parse", note))
t.eq(git("-C", "../origin.git", "for-each-ref", branch), "")

local function add_remote(keys, name, url)
  press "M"
  press(keys)
  h.eventually(function() return t.screen():find("Remote name", 1, true) end, "remote name prompt")
  answer(name)
  h.eventually(function() return t.screen():find("Remote url", 1, true) end, "remote URL prompt")
  press "<home> C-k"
  answer(url)
end

git("update-ref", "refs/remotes/origin/stale", "HEAD")
add_remote("a", "-p", "../origin.git")
h.eventually(function() return git("for-each-ref", "refs/remotes/-p/main") ~= "" end, "fetched -p")
t.eq(git("rev-parse", "refs/remotes/-p/main"), git("rev-parse", "origin/main"))
t.eq(git("rev-parse", "refs/remotes/origin/stale"), git("rev-parse", "HEAD"), "origin was not pruned")

add_remote("- f a", "-dash", "../origin.git ")
t.eq(git("config", "remote.-dash.url"), "../origin.git ")
git("config", "remote.-dash.url", "../origin.git")
press "g"
press "f e"
answer("-dash")
t.eq(git("rev-parse", "refs/remotes/-dash/main"), git("rev-parse", "origin/main"))

git("update-ref", "refs/heads/-über", "HEAD")
git("symbolic-ref", "HEAD", "refs/heads/-über")
press "g"
press "b u"
answer("-dash/main")
t.eq(git("config", "branch.-über.remote"), "-dash")
press "C-q"
press "b C u"
t.eq(t.git.git(h.dir, "config", "--get", "branch.-über.remote").code, 1)
