-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
r.git("mv", "a.txt", "recipe.txt")
t.git.open(r.dir)
t.open(r.dir .. "/recipe.txt")
t.lua [[ ned.buffer.current():insert(0, "draft ") ]]
t.keys "C-x g"
r.idle()
t.keys "k"
r.shows "Undo rename a.txt -> recipe.txt"
t.keys "y"
r.idle()
t.keys "q"
r.run "file.save"
r.eventually(function() return r.read("a.txt") == "draft a\n" end, "saved under the original name")
t.eq(r.read("recipe.txt"), nil)
