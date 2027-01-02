-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox
-- ext: git

local t = ned.test
local h = dofile(t.root() .. "/tests/scenarios/git-menus/support/driver.lua")
local git, press = h.git, h.press

-- A push remote can have incoming commits even before we set an upstream.
git("branch", "--unset-upstream", "main")
git("config", "remote.pushDefault", "origin")
git("update-ref", "-d", "refs/remotes/origin/main")
h.status()
local repo = t.git.open(h.dir)
local function refresh()
  -- External config changes can replace the section under point. Let the
  -- status view publish the new target before dispatching a menu action.
  t.git.refresh(repo)
  h.settle()
end

local incoming = "Unpulled from origin/main"
t.ok(not t.buffer("demo"):find(incoming, 1, true))
press "f p"
t.ok(t.buffer("demo"):find(incoming .. " (1)", 1, true), t.buffer("demo"))
press "j f p TAB"
local tip = git("rev-parse", "--short", "origin/main")
t.ok(t.buffer("demo"):find(tip .. " origin/main Upstream change", 1, true), t.buffer("demo"))
press "<down> RET"
t.ok((t.buffer("revision: demo") or ""):find(tip, 1, true), t.screen())
press "q"
git("branch", "--set-upstream-to=origin/main", "main")
press "g"
local _, sections = t.buffer("demo"):gsub(incoming, "")
t.eq(sections, 1, "the upstream and push remote share one incoming list")
git("config", "--unset", "remote.pushDefault")

for _, stale in ipairs({ "gone", "gone@work", "cleared" }) do
  if stale == "cleared" then
    git("remote", "add", stale, "../origin.git")
    git("config", "--unset", "remote.cleared.url")
    git("update-ref", "refs/remotes/cleared/main", "HEAD")
  end
  git("config", "branch.main.remote", stale)
  git("init", "-q", "--bare", "-b", "main", stale)
  refresh()
  for _, menu in ipairs({ "P", "F" }) do
    press(menu)
    t.ok(h.menu():find("replacing invalid", 1, true), h.menu())
    press "u"
    t.ok((t.buffer("Minibuf-1") or ""):find("upstream of main", 1, true), t.screen())
    press "C-g"
  end
  t.eq(git("-C", stale, "for-each-ref"), "")
end

press "M"
t.ok(h.menu():find("remote.cleared.url", 1, true), h.menu())
press "C-q"
git("config", "remote.cleared.pushurl", "../push.git")
git("init", "-q", "--bare", "../push.git")
refresh()
press "P u"
t.eq(git("-C", "../push.git", "rev-parse", "refs/heads/main"), git("rev-parse", "HEAD"))
t.eq(git("-C", "cleared", "for-each-ref"), "")
git("remote", "remove", "cleared")
git("remote", "remove", "origin")
refresh()
local index = git("ls-files", "--stage")
for _, keys in ipairs { "F U", "M S", "M U", "M C S", "M C U" } do
  press(keys)
  t.eq(git("ls-files", "--stage"), index, keys)
  press "C-g"
end
press "F"
t.ok(h.menu():find("upstream", 1, true), h.menu())
press "u"
t.ok((t.buffer("Minibuf-1") or ""):find("upstream of main", 1, true), t.screen())
press "C-g"
git("branch", "--set-upstream-to=feature/x", "main")
refresh()
press "M"
t.ok(not h.menu():find("Configure...", 1, true), h.menu())
press "C-g"
press "P"
t.ok(not h.menu():find("explicit refspecs", 1, true), h.menu())
t.ok(h.menu():find("feature/x", 1, true), h.menu())
press "C-g"
press "o"
t.ok(not h.menu():find("Unpopulate", 1, true), h.menu())
