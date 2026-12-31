-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local g = dofile(t.root() .. "/tests/data/git/prompt-at-point.lua")
g.command("git.status_dwim")
g.point("demo", "new.txt")
local function args(keys)
  t.keys(keys)
  t.ok(t.git.wait(20000))
  return t.lua [[ return table.concat(ned.menu.args(), " ") ]]
end
t.eq(args("w - 3 - c"), "--scissors")
args("C-x C-s C-q")
local once = args("h 3")
t.ok(once:find("--3way", 1, true), "3-way apply turns the switch on")
t.ok(once:find("--scissors", 1, true), "Other settings survive")
t.eq(args("C-q w"), "--scissors", "Ordinary apply uses the saved value")
