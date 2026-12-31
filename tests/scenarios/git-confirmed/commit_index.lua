-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
r.commit("Directory", { ["dir/file"] = "nested\n" })
r.git("rm", "-qr", "dir")
r.write("dir", "replacement\n")
r.git("add", "dir")
r.write("b.txt", "first edit\n")
r.open()
r.run "git.log_current"
r.shows "Directory"
t.lua [[ ned.view.current():set_selections({ ned.buffer.current():text():find("Directory", 1, true) - 1 }) ]]
r.run "git.commit_fixup"
r.shows "Target commit"
r.write("b.txt", "later edit\n")
t.keys "RET"
r.idle()
t.eq(r.git("log", "-1", "--format=%s"), "fixup! Directory")
t.eq(r.git("show", "HEAD:dir"), "replacement")
t.eq(r.git("show", "HEAD:b.txt"), "b")
t.eq(r.read("b.txt"), "later edit\n")
