-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local h = dofile(t.root() .. "/tests/scenarios/git-menus/support/driver.lua")
h.status()
h.press "Z"
h.press "l"
t.ok(t.lua("return ned.buffer.current().name"):find("worktrees:", 1, true))
h.press "q"
t.eq(t.lua("return ned.buffer.current().name"), "demo")

h.press "Z"
h.press "- n s"
t.ok(t.screen():find("default HEAD", 1, true), t.screen())
h.answer ""
h.answer ""
h.answer ""
local files = h.git("-C", "../demo-HEAD", "ls-files", "-t")
t.ok(files:find("H README.md", 1, true) and files:find("S src/lib.rs", 1, true), files)
t.eq(h.git("branch", "--show-current"), "main")
