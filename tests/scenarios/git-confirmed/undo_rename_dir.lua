-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
r.git("mv", "a.txt", "recipe.txt")
r.write("a.txt/notes", "keep\n")
r.open()
t.keys "C-x g"
r.idle()
t.keys "M-2"
r.idle()
local at = assert(t.buffer("repo"):find("a.txt -> recipe.txt", 1, true))
t.lua(("ned.view.current():set_selections({%d})"):format(at - 1))
t.keys "k"
r.echoes "a.txt is a directory"
t.eq(r.git("ls-files", "--", "a.txt", "recipe.txt"), "recipe.txt")
