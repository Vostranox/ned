-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local g = assert(loadfile(t.root() .. "/tests/data/git/prompt-at-point.lua"))("linear")
g.git("tag", "-d", "v1.0")
t.lua [[require("ned.git.menus")["git.branch"].detail = 7]]
g.command("git.status")
t.ok(t.git.wait(20000))
local function absent(key, labels)
  t.keys(key)
  t.ok(t.git.wait(20000))
  local menu = assert(t.buffer("menu"))
  for _, label in ipairs(labels) do
    t.ok(not menu:find(label, 1, true), menu)
  end
  t.keys "C-g"
end
absent("b", { "shelve", "remote ref", "Update default branch", "pushRemote", "pushDefault" })
absent("t", { "delete", "prune" })
g.git("switch", "--detach", "HEAD")
absent("b", { "spin-off", "spin-out" })
g.git("branch", "-D", "main")
absent("b", { "rename", "reset", "delete" })
