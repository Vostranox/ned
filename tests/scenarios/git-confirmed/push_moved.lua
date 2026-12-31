-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Push, pull and rebase refuse to switch targets while the menu is open.
-- ext: git, proc

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
r.git("clone", "-q", "--bare", ".", "../origin.git")
r.git("remote", "add", "origin", "../origin.git")
r.git("config", "remote.pushDefault", "origin")
r.git("push", "-q", "-u", "origin", "main")
r.git("switch", "-q", "-c", "feature")
r.git("push", "-q", "-u", "origin", "feature")
local feature = r.commit("Feature", { ["f.txt"] = "feature\n" })
r.git("switch", "-q", "main")
local mine = r.commit("Mine", { ["m.txt"] = "main\n" })
r.git("switch", "-q", "feature")
r.open()
local origin = r.top .. "/origin.git"
local function remote(name) return r.git_in(origin, "rev-parse", name) end
local base = remote "main"

local function menu(command, shown)
  r.run(command)
  -- The command picker can show the same words in another command's description.
  r.eventually(function()
    return t.lua [[ return ned.keymap.lookup("C-q").cmd == "menu.quit_all" ]]
      and t.screen():find(shown, 1, true)
  end, shown)
end

r.git("remote", "add", "fresh", "../origin.git")
for _, key in ipairs { "u", "p" } do
  local field = key == "u" and "remote" or "pushRemote"
  for _, name in ipairs { "origin", "fresh" } do
    r.git("update-ref", "refs/remotes/" .. name .. "/stale", "HEAD")
  end
  menu("git.fetch", "Fetch from")
  r.git("config", "branch.feature." .. field, "fresh")
  t.keys("- p " .. key)
  r.eventually(function() return not r.has("origin/stale") end, "pruned the remote shown")
  r.idle()
  t.ok(r.has("fresh/stale"), "the unseen remote is untouched")
  r.git("config", "--unset", "branch.feature." .. field)
  if field == "remote" then r.git("config", "branch.feature.remote", "origin") end
end
r.git("clone", "-q", "--bare", ".", "../fork.git")
r.git("remote", "set-url", "fresh", "../fork.git")
r.git("update-ref", "refs/remotes/origin/stale", "HEAD")
menu("git.fetch", "Fetch from")
r.git("remote", "rename", "origin", "upstream")
r.git("remote", "rename", "fresh", "origin")
t.ok(r.has("upstream/stale") and r.has("origin/stale"), "both remotes have a stale tracking ref")
t.keys "- p u"
r.eventually(function() return not r.has("upstream/stale") end, "pruned the displayed remote after its rename")
r.idle()
t.ok(r.has("origin/stale"), "the replacement remote was not pruned")
r.git("remote", "remove", "origin")
r.git("remote", "rename", "upstream", "origin")
for _, keys in ipairs { "- f u", "p" } do
  menu("git.push", "origin/feature")
  r.git("switch", "-q", "main")
  t.keys(keys)
  r.echoes "feature is no longer checked out"
  r.idle()
  t.eq(remote "main", base, "the other branch is not pushed")
  t.eq(remote "feature", base)
  r.git("switch", "-q", "feature")
end
for _, keys in ipairs { "u", "p" } do
  menu("git.pull", "origin/feature")
  r.git("switch", "-q", "main")
  t.keys(keys)
  r.echoes "feature is no longer checked out"
  r.idle()
  t.eq(r.git("rev-parse", "main"), mine)
  r.git("switch", "-q", "feature")
end

for _, key in ipairs { "u", "p" } do
  menu("git.rebase", "origin/feature")
  r.git("switch", "-q", "main")
  t.keys(key)
  r.echoes "nothing was rebased"
  r.idle()
  t.eq(r.git("rev-parse", "main"), mine)
  r.git("switch", "-q", "feature")
end

for _, command in ipairs { "git.push", "git.rebase" } do
  menu(command, "origin/feature")
  r.git("config", "branch.feature.merge", "refs/heads/main")
  t.keys "u"
  r.echoes "changed meanwhile"
  r.idle()
  t.eq(remote "main", base, "the new upstream is not pushed to unseen")
  t.eq(r.git("rev-parse", "feature"), feature, "the branch stays at its original tip")
  r.git("config", "branch.feature.merge", "refs/heads/feature")
end

-- Both tracking refs exist and point to the same commit. Only Git's mapping changes.
menu("git.rebase", "origin/feature")
r.git("config", "remote.origin.fetch", "+refs/heads/feature:refs/remotes/origin/main")
t.keys "u"
r.echoes "nothing was rebased"
r.idle()
t.eq(r.git("rev-parse", "feature"), feature)
r.git("config", "remote.origin.fetch", "+refs/heads/*:refs/remotes/origin/*")

menu("git.push", "origin/feature")
t.keys "u"
r.eventually(function() return remote "feature" == feature end, "the branch shown is pushed")
t.eq(remote "main", base)

r.git("push", "-q", "origin", "main~1:refs/heads/other", "main")
r.git("fetch", "-q", "origin")
r.git("branch", "-q", "--no-track", "base", "main~1")
r.git("branch", "-q", "--set-upstream-to=origin/main", "base")
r.git("switch", "-q", "-c", "work")
r.git("branch", "-q", "--set-upstream-to=base", "work")
r.git("push", "-q", "-f", "origin", "feature:refs/heads/other")
t.lua [[ require("ned.git.menus")["git.pull"].detail = 7 ]]
local before = r.git("rev-parse", "base")
menu("git.pull", "Pull into base from")
r.git("config", "branch.base.merge", "refs/heads/other")
t.keys "U"
r.echoes "The targets of work changed meanwhile: nothing was pulled"
r.idle()
t.eq(r.git("rev-parse", "base"), before, "base gets nothing from a branch the menu did not show")
r.git("config", "branch.base.merge", "refs/heads/main")
menu("git.pull", "Pull into base from")
t.keys "U"
r.eventually(function() return r.git("rev-parse", "base") == mine end, "the branch shown is pulled")
r.idle()

r.git("notes", "add", "-m", "private")
r.git("init", "-q", "--bare", "../public.git")
r.run "git.push_notes"
r.shows "Push notes"
r.git("remote", "rename", "origin", "private")
r.git("remote", "add", "origin", "../public.git")
t.keys "RET"
r.answer("Push refs/notes/commits to remote", "private")
local note = r.git("rev-parse", "refs/notes/commits")
r.eventually(function()
  return r.git_in(origin, "for-each-ref", "--format=%(objectname)", "refs/notes/commits") == note
end, "notes reached the chosen remote")
t.eq(r.git("-C", "../public.git", "for-each-ref"), "", "the replacement did not receive the note")
