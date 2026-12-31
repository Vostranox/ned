-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git, proc

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
r.write("a.txt", "staged\n")
r.git("add", "a.txt")
r.hook("pre-commit", [[
touch .git/checking
while test -e .git/checking; do sleep .02; done
]])
r.open()
t.keys "C-x g"
r.idle()
t.keys "c c"
r.eventually(function() return r.read(".git/checking") end, "pre-commit is running")
t.keys "q t"
t.type "writing "
assert(os.remove(r.dir .. "/.git/checking"))
r.eventually(function() return (t.buffer("COMMIT_EDITMSG") or ""):find("#") end, "the message opens")
t.keys "t e x t"
t.settle()
t.eq(t.buffer("README"), "writing textreadme\n")
t.keys "ESC"
r.run "git.commit"
r.eventually(function() return t.lua("return ned.buffer.current().name") == "COMMIT_EDITMSG" end, "visit the message")
t.keys "C-c C-k"
r.idle()
