-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
local base = r.git("rev-parse", "HEAD")
local tip = r.commit("Selected", { ["a.txt"] = "tip\n" })
r.open()
r.run "git.cherry_spinoff"
r.answer("Move cherry", tip)
r.answer("Create branch", "spun")
r.answer("starting at", "HEAD^")
r.idle()
t.eq(r.git("branch", "--show-current"), "spun")
t.eq(r.git("rev-parse", "HEAD"), tip)
t.eq(r.git("rev-parse", "main"), base)
t.eq(r.git("status", "--porcelain"), "")
