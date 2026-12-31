-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
r.commit("Chosen", { ["a.txt"] = "other\n" })
r.open()
r.run "git.reshelve_since"
r.eventually(function() return t.lua("return ned.buffer.current().name"):find("^git%-log%-select") end, "log")
r.shows "Chosen"
t.keys "."
r.shows "Date for first commit"
local tip = r.commit("Unseen", { ["b.txt"] = "new\n" })
t.keys "RET"
r.idle()
t.eq(r.git("rev-parse", "HEAD"), tip)
