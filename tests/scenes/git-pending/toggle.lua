-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- size: 120x36
-- ext: git, api

-- The first hunk fades on both sides of the divider. Point is on its unfaded successor.
local t = ned.test
local dir = dofile(t.root() .. "/tests/scenes/git-pending/untracked.lua")
t.keys "M-4"
t.ok(t.git.wait(20000))
local at = assert(("\n" .. t.buffer("demo")):find("\n@@ -1,6 +1,6 @@\n", 1, true)) - 1
t.lua(("ned.view.current():set_selections({%d})"):format(at))
t.ok(t.api.wait_screen("line 3 changed", 10000), t.screen())
t.git.lock(dir)
t.keys "s"
t.ok(t.git.busy(10000))
t.keys "|"
t.ok(t.api.wait_screen("│", 10000), t.screen())
t.ok(t.screen():find("3 line 3%s+│%s+3 line 3 changed"), t.screen())
t.hold_snapshots(true)
t.git.unlock(dir)
t.ok(t.git.wait(20000))
