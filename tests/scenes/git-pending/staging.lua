-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- size: 100x30
-- ext: git

-- Hold the frame that shows the wait so the write can finish before the scene is rendered.
local t = ned.test
local dir = dofile(t.root() .. "/tests/scenes/git-pending/untracked.lua")
t.git.lock(dir)
t.keys "s"
t.ok(t.git.busy(10000))
t.ok(t.screen():find("waiting for index.lock", 1, true), t.screen())
t.hold_snapshots(true)
t.git.unlock(dir)
t.ok(t.git.wait(20000))
