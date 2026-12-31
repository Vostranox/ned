-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
r.git("switch", "-q", "-c", "topic")
r.commit("Clash", { ["a.txt"] = "topic\n" })
local later = r.commit("Later", { ["private.log"] = "public\n" })
r.git("switch", "-q", "main")
r.commit("Main", { ["a.txt"] = "main\n" })
t.eq(t.git.git(r.dir, "rebase", "main", "topic").code, 1)
r.write(".git/info/exclude", "*.log\n")
local conflict = r.read("a.txt")
r.write("a.txt", "first resolution\n")
r.open()
r.run "git.rebase_abort"
r.shows '"a.txt" — Abort this rebase?'
r.write("private.log", "mine\n")
t.keys "y"
r.idle()
t.eq(r.read("private.log"), "mine\n")
t.ok(r.has("REBASE_HEAD"))

r.write("a.txt", conflict)
r.run "git.rebase_skip"
r.idle()
t.eq(r.read("private.log"), "mine\n")
t.ok(r.has("REBASE_HEAD"))
r.write("a.txt", "resolved\n")
r.git("add", "a.txt")
r.run "git.rebase_continue"
r.idle()
t.eq(r.read("private.log"), "mine\n")
t.ok(r.has("REBASE_HEAD"))
t.eq(r.git("show", ":a.txt"), "resolved")

r.write(".git/rebase-merge/git-rebase-todo", "reset " .. later .. "\n")
r.run "git.rebase_continue"
r.idle()
t.eq(r.read("private.log"), "mine\n")
t.ok(r.has("REBASE_HEAD"))
