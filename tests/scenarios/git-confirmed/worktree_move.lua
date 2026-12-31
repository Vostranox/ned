-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
r.git("worktree", "add", "-q", "-b", "side", "../linked")
local original = assert(r.read("linked/a.txt", r.top))
r.write("dest/keep", "", r.top)
t.open(r.top .. "/linked/a.txt")
t.lua [[
  moving = ned.buffer.current()
  moving:insert(0, "edited ")
]]
r.open()
r.run "git.worktree_move"
r.answer("Move worktree", "")
r.answer("linked to", "../dest/")
r.eventually(function()
  local path = t.lua [[ return moving.path ]]
  return path:gsub("\\", "/"):find("/dest/linked/a.txt", 1, true)
end, "the edited buffer follows the linked checkout")
t.lua [[ ned.window.current():set_buffer(moving) ]]
r.run "file.save"
r.eventually(function() return r.read("dest/linked/a.txt", r.top) == "edited " .. original end, "save in the moved tree")
t.eq(r.read("linked/a.txt", r.top), nil)

-- A nested checkout named like its parent does not make a new destination a container.
r.write("dest/linked/linked/.git", "gitdir: ../../elsewhere\n", r.top)
r.open()
r.run "git.worktree_move"
r.answer("Move worktree", "")
r.answer("linked to", "../renamed")
r.eventually(function()
  local path = t.lua [[ return moving.path ]]
  return path:gsub("\\", "/"):find("/dest/renamed/a.txt", 1, true)
end, "a new name belongs to the moved checkout itself")
t.eq(r.read("dest/renamed/a.txt", r.top), "edited " .. original)
