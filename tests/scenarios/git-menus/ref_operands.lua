-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local h = dofile(t.root() .. "/tests/scenarios/git-menus/support/driver.lua")
local git, press = h.git, h.press
git("branch", "done", "main^")
local tip = git("rev-parse", "done")
h.status()
press "Z"
press "c"
h.answer "-d"
h.answer "done"
press "RET"
t.eq(git("rev-parse", "refs/heads/done"), tip)

git("update-ref", "refs/tags/HEAD", tip)
press "t"
press "r"
press "<backspace> <backspace> <backspace> <backspace>"
h.answer "-d"
t.eq(git("rev-parse", "refs/tags/HEAD"), tip)
