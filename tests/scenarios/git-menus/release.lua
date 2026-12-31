-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local h = dofile(t.root() .. "/tests/scenarios/git-menus/support/driver.lua")
local git, press, answer = h.git, h.press, h.answer
git("tag", "-d", "v1.0")
h.status()
press "t"
press "r"
answer "v1.0"
local released = git("rev-parse", "HEAD")
git("commit", "--allow-empty", "-m", "Next change")
answer "First release"
t.eq(git("rev-parse", "v1.0^{commit}"), released, "the tag stays on the proposed release")
t.eq(git("tag", "-l", "--format=%(contents:subject)", "v1.0"), "First release")

git("commit", "--allow-empty", "-m", "Release version v1.1")
press "t"
press "r"
t.eq(git("tag", "--points-at", "HEAD"), "v1.1", "the subject already carries the prefix")

press "t"
press "- e t"
answer "manual"
answer "main"
answer "Edited"
t.eq(git("tag", "-l", "--format=%(contents:subject)", "manual"), "Edited")
