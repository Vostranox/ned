-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git, proc

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
t.scheme "emacs"
r.write("a.txt", "staged\n")
r.git("add", "a.txt")
r.hook("pre-commit", "printf x >>.git/commit-count\n")
r.open()
r.run "git.status_dwim"
r.idle()
t.keys "c c c c"
r.eventually(function() return t.lua("return ned.buffer.current().name") == "COMMIT_EDITMSG" end, "message")
t.type "Once"
t.keys "C-x C-s"
r.eventually(function() return r.read(".git/COMMIT_EDITMSG"):find("Once") end, "saved")
r.run "git.commit_create"
t.keys "C-c C-c"
r.idle()
t.eq(r.read(".git/commit-count"), "x", "only one commit ran its hook")
t.eq(r.git("log", "-1", "--format=%s"), "Once")
t.eq(r.git("show", "HEAD:a.txt"), "staged")
