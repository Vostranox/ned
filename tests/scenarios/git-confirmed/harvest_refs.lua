-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
local base = r.git("rev-parse", "HEAD")
r.git("switch", "-qc", "(topic)")
local pick = r.commit("Change ü here", { picked = "picked\n" })
r.git("switch", "-q", "main")
r.git("tag", "(topic)", base)
r.open()
r.run "git.cherry_harvest"
r.answer("Harvest cherry", ":/Change ü here")
r.idle()
t.eq(r.git("rev-parse", "main"), pick)
t.eq(r.git("rev-parse", "refs/heads/(topic)"), base)
t.eq(r.git("rev-parse", "refs/tags/(topic)"), base)

r.git("update-ref", "refs/heads/-sonder", base)
r.run "git.cherry_donate"
r.answer("Donate cherry", "HEAD")
r.answer("Move 1 cherry to branch", "-sonder")
r.idle()
t.eq(r.git("rev-parse", "refs/heads/-sonder"), pick)
t.eq(r.git("rev-parse", "main"), base)
t.eq(r.git("branch", "--show-current"), "main")
