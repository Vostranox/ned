-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- size: 120x30
-- ext: git

-- The refs view groups branches, remotes and tags and identifies the checked-out branch.

local t = ned.test
t.scheme "ned-adv360"
local dir = t.git.fixture("demo")
t.git.git(dir, "branch", "topic", "HEAD~2")
t.open(dir .. "/b.txt")
t.git.wait(20000)
t.keys "C-x g"
t.git.wait(20000)
t.keys "y y"
t.git.wait(20000)
t.keys "C-x 1"
t.git.wait(20000)
t.settle()
t.ok(t.screen():find("▼ Branches  3", 1, true), t.screen())
