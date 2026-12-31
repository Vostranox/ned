-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
r.write("draft", "keep\n")
r.git("add", "-N", "draft")
r.open()
t.keys "C-x g"
r.idle()
t.keys "c c"
r.shows "Commit all changes to tracked files"
t.keys "n"
r.idle()
r.run "git.stash_both"
r.answer("Stash message", "intent")
r.eventually(function() return r.git("status", "--porcelain") == "" end, "the placeholder is cleaned up")
r.idle()
t.eq(r.git("show", "stash@{0}:draft"), "keep")

-- A real empty file has the same blob in the index and is ready to commit.
r.write("empty", "")
r.git("add", "empty")
t.keys "c c"
r.eventually(function() return (t.buffer("COMMIT_EDITMSG") or ""):find("empty") end, "commit the empty file")
t.keys "C-c C-k"
r.idle()
