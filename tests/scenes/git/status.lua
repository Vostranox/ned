-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- size: 120x30
-- ext: git

-- The status view shows the repository header, section bands and expanded file hunks.

local t = ned.test
t.scheme "ned-adv360"
local dir = t.git.fixture("demo")
t.open(dir .. "/a.txt")
t.git.wait(20000)
t.keys "C-x g"
t.git.wait(20000)
t.keys "C-x 1 M-2"
t.git.wait(20000)
local function go(line)
  local at = ("\n" .. t.buffer("demo")):find("\n" .. line .. "\n", 1, true)
  t.ok(at, "no line " .. line)
  t.lua(("ned.view.current():set_selections({%d})"):format(at - 1))
end
go "modified   a.txt"
t.keys "TAB"
t.git.wait(20000)
-- Word highlighting depends on when the background diff finishes.
t.keys "M-x"
t.type "git.diff_toggle_refine_hunk"
t.keys "RET"
t.git.wait(20000)
go "Unstaged changes (2)"
t.settle()
t.ok(t.screen():find("▼ Unstaged changes  2", 1, true), t.screen())
