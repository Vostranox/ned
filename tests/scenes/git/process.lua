-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- size: 120x30
-- ext: git

-- The process buffer folds the earlier successful command and leaves the newest one open.

local t = ned.test
t.scheme "ned-adv360"
local dir = t.git.fixture("demo")
t.open(dir .. "/b.txt")
t.git.wait(20000)
t.keys "C-x g"
t.git.wait(20000)
t.keys "j n s"
t.git.wait(20000)
t.keys "j u s"
t.keys "y"
t.git.wait(20000)
t.keys "$"
t.git.wait(20000)
t.keys "C-x 1"
t.git.wait(20000)
-- The process window follows the latest command. Show its folded predecessor too.
t.lua "ned.view.current():scroll(-2)"
t.settle()
t.ok(t.screen():find("▶   0 git … add -- new.txt tmpdir/", 1, true), t.screen())
t.ok(t.screen():find("▼   0 git … add -u .", 1, true), t.screen())
t.eq(t.lua [[
  local b, v = ned.buffer.current(), ned.view.current()
  return b:line(b:line_col(v:selections()[1].head).line)
]], "  0 git … add -u .")
