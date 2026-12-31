-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git, proc

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
r.git("tag", "elsewhere", r.git("commit-tree", "HEAD^{tree}", "-m", "Another history"))
r.git("remote", "add", "origin", "../origin.git")
r.wrap [[
case " $* " in
  *" branch --show-current "*|*" config -z --list "*|*" for-each-ref --count="*)
    while test -f .git/slow; do sleep .02; done ;;
esac
]]
r.open()
t.keys "C-x g"
r.idle()
r.write(".git/slow", "")
t.keys "t"
local menu = t.screen()
assert(os.remove(r.dir .. "/.git/slow"))
for _, label in ipairs { "release", "delete", "prune" } do
  t.ok(menu:find(label, 1, true), menu)
end
t.keys "t"
r.shows "Create tag"
t.keys "C-g"
r.git("config", "tag.gpgSign", "true")
r.run "git.tag_create"
r.answer("Create tag", "signed")
r.answer("Place tag on", "main")
r.shows "Message for tag signed"
t.keys "C-g"
