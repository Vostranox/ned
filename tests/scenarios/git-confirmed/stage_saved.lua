-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
r.open()
t.lua [[ ned.buffer.current():insert(0, "draft ") ]]
r.run "git.file_stage"
r.shows "stage the saved file"
assert(os.remove(r.dir .. "/README"))
r.write("README/notes", "private\n")
t.keys "y"
r.echoes "README changed since it was shown"
r.idle()
t.eq(r.git("diff", "--cached"), "")
