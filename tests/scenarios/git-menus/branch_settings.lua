-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local h = dofile(t.root() .. "/tests/scenarios/git-menus/support/driver.lua")
h.git("config", "branch.autoSetupMerge", "simple")
h.git("config", "branch.main.rebase", "m")
h.git("config", "pull.rebase", "i")
h.git("config", "branch.main.pushRemote", ".")
h.git("config", "--add", "branch.main.merge", "refs/heads/feature/x")
h.status()
h.press "b"
h.press "C"
local menu = h.menu()
for _, value in ipairs { "*simple*", "*merges*", "*interactive*", "*.*", "refs/heads/main", "refs/heads/feature/x" } do
  t.ok(menu:find(value, 1, true), menu)
end
h.press "a m"
t.ok(not h.menu():find("*simple*", 1, true), h.menu())
for _ = 1, 5 do h.press "a m" end
t.eq(h.git("config", "branch.autoSetupMerge"), "simple")
