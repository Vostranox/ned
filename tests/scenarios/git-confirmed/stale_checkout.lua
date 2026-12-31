-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
local base = r.git("rev-parse", "HEAD")
r.git("switch", "-q", "-c", "topic")
r.commit("Patch", { ["a.txt"] = "topic\n" })
local mail = r.git("format-patch", "-1", "-o", "..")
r.git("switch", "-q", "main")
r.commit("Middle", { ["a.txt"] = "main\n" })
r.commit("Bad", { extra = "bad\n" })
r.open()
local function start()
  r.run "git.bisect_start"
  r.answer("Start bisect with bad", "HEAD")
  r.answer("Good revision", base)
  r.idle()
end

-- The worktree matches HEAD but the index must still block bisect.
r.write("a.txt", "staged\n")
r.git("add", "a.txt")
r.write("a.txt", "main\n")
start()
r.echoes "Cannot bisect with uncommitted changes"
t.eq(r.git("show", ":a.txt"), "staged")
r.git("restore", "--staged", "a.txt")

-- The stat data still describes LF bytes. Git checks out CRLF now.
r.git("config", "core.autocrlf", "true")
r.write("b.txt", "b\r\n")
start()
t.ok(r.read(".git/BISECT_LOG"), "bisect started")
r.git("bisect", "reset")

-- Bisect can refresh the cached sizes. Start AM with LF bytes again.
r.git("config", "core.autocrlf", "false")
r.write("b.txt", "b\n")
r.git("add", "b.txt")
t.ok(t.git.git(r.dir, "am", mail).code ~= 0)
t.ok(r.read(".git/rebase-apply/applying"), "am stopped on the patch")
r.git("config", "core.autocrlf", "true")
r.write("a.txt", "resolved\r\n")
r.git("add", "a.txt")
r.write("b.txt", "edited\r\n")
r.run "git.am_continue"
r.idle()
t.eq(r.read(".git/rebase-apply/applying"), nil)
t.eq(r.git("show", "HEAD:a.txt"), "resolved")
t.eq(r.read("b.txt"), "edited\r\n")
t.eq(r.git("show", "HEAD:b.txt"), "b")
