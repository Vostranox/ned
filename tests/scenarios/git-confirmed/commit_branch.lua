-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
local head = r.git("rev-parse", "HEAD")
r.write("a.txt", "staged\n")
r.git("add", "a.txt")
r.open()
r.run "git.commit_create"
r.eventually(function() return t.lua("return ned.buffer.current().name") == "COMMIT_EDITMSG" end, "message")
t.lua [[ ned.buffer.current():insert(0, "For main") ]]
r.git("switch", "-q", "-c", "other")
t.keys "C-c C-c"
r.idle()
t.eq(r.git("rev-parse", "other"), head)
t.eq(r.git("show", ":a.txt"), "staged")
t.ok(r.read(".git/COMMIT_EDITMSG"):find("For main", 1, true))
