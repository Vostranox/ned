-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git, proc

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
r.wrap [[
case " $* " in
  *" add -u . "*)
    : >.git/staging
    while test -f .git/staging; do sleep .02; done ;;
esac
]]
r.write("a.txt", "stage this\n")
r.open()
t.keys "C-x g"
r.idle()
t.keys "S"
r.eventually(function() return r.read(".git/staging") end, "stage all holds the index")
t.keys "q"
r.run "git.file_rename"
r.shows "Rename README to file"
t.keys "<end>"
t.type ".new"
t.keys "RET"
t.advance(300)
t.settle()
t.keys "C-g"
t.settle()
assert(os.remove(r.dir .. "/.git/staging"))
r.idle()
t.eq(r.git("show", ":a.txt"), "stage this")
t.eq(r.read("README"), "readme\n")
t.eq(r.read("README.new"), nil)
