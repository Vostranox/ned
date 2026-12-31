-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
r.git("switch", "-q", "-c", "topic")
r.commit("Add a log", { ["private.log"] = "tracked\n" })
r.git("switch", "-q", "main")
r.write(".git/info/exclude", "*.log\n")
r.write("private.log", "local\n")
r.open()
r.run "git.cherry_apply"
r.answer("Apply changes", "topic")
r.idle()
t.eq(r.read("private.log"), "local\n")
t.eq(r.git("diff", "--cached", "--name-only"), "")
