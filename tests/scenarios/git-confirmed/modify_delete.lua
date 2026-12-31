-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Each side deleted one file that the other modified.
-- ext: git

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
r.git("switch", "-q", "-c", "topic")
r.git("rm", "-q", "b.txt")
r.commit("On topic", { ["a.txt"] = "theirs\n" })
r.git("switch", "-q", "main")
r.git("rm", "-q", "a.txt")
r.commit("On main", { ["b.txt"] = "ours\n" })
t.eq(t.git.git(r.dir, "merge", "-q", "topic").code, 1)
r.write("b.txt", "edited\n") -- Git can print a patch after this path's conflict marker.
r.open()
t.keys "C-x g"
r.idle()
t.keys "M-2"
r.idle()
local status = t.buffer "repo"
t.ok(status:find("Unstaged changes (2)", 1, true), status)
t.ok(not status:find("Staged changes", 1, true), status)
t.ok(status:find("unmerged   b.txt", 1, true), status)
local at = assert(status:find("unmerged   a.txt", 1, true), status)
t.lua(("ned.view.current():set_selections({%d})"):format(at - 1))
t.keys "s"
r.idle()
t.eq(r.git("show", ":a.txt"), "theirs")
t.eq(r.git("diff", "--name-only", "--diff-filter=U"), "b.txt")

status = t.buffer "repo"
at = assert(status:find("unmerged   b.txt", 1, true), status)
t.lua(("ned.view.current():set_selections({%d})"):format(at - 1))
t.keys "s"
r.idle()
t.eq(r.git("show", ":b.txt"), "edited")
t.eq(r.git("ls-files", "-u"), "")
