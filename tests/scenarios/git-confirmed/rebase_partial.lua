-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
t.lua [[ ned.opt.language.cc_program = "no-grammar-compiler" ]]
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
r.commit("Chosen", { ["b.txt"] = "new\n" })
r.write("a.txt", "index only\n")
r.git("add", "a.txt")
r.write("a.txt", "on disk\n")
local index = r.git("write-tree")
r.open()
r.run "git.rebase_interactive"
r.eventually(function() return t.lua("return ned.buffer.current().name"):find("^git%-log%-select") end, "log")
r.shows "Chosen"
t.keys "."
r.eventually(function() return t.lua("return ned.buffer.current().name") == "git-rebase-todo" end, "todo")
t.keys "C-c C-k"
r.idle()
if r.git("help", "--config"):find("stash.index", 1, true) then
  t.eq(r.git("write-tree"), index)
else
  t.eq(r.git("rev-parse", "refs/wip/partial/main^2^{tree}"), index)
end
t.eq(r.read("a.txt"), "on disk\n")
