-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
t.lua [[ ned.opt.language.cc_program = "no-grammar-compiler" ]]
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
r.git("switch", "-qc", "topic")
r.commit("Topic", { topic = "one\n" })
r.git("switch", "-q", "main")
r.commit("Mine", { mine = "two\n" })
r.open()
r.run "git.status_dwim"
r.idle()
t.keys "c - a C-x C-s"
r.idle()
t.keys "C-g m n"
r.answer("Merge", "topic")
r.idle()
t.ok(r.has("MERGE_HEAD"))
r.write("a.txt", "unfinished\n")
t.keys "g"
r.idle()
t.keys "m m"
r.eventually(function() return t.lua("return ned.buffer.current().name") == "COMMIT_EDITMSG" end, "message")
t.keys "C-c C-c"
r.idle()
t.eq(r.git("rev-parse", "HEAD^2"), r.git("rev-parse", "topic"))
t.eq(r.git("show", "HEAD:a.txt"), "a")
t.eq(r.git("status", "--porcelain"), " M a.txt")
