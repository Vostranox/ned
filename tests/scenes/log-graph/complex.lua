-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- size: 115x28
-- ext: git
-- The log graph shows branch and merge lines alongside refs.

local t = ned.test
t.scheme "ned-adv360"
local dir = t.git.fixture("wide-log")
local repo = t.git.open(dir)
t.open(dir .. "/README.md")
t.git.wait(20000)
t.keys "C-x g"
t.git.wait(20000)
t.keys "l"
t.keys "- g"
t.keys "- d"
t.keys "l"
for _ = 1, 200 do
  t.git.wait_idle(repo, 100)
  t.settle()
  if (t.buffer("log: wide-log") or ""):find("Start integration", 1, true) then
    break
  end
end
t.keys "C-x 1"
t.settle()
t.ok(t.screen():find("Publish integration", 1, true), t.screen())
