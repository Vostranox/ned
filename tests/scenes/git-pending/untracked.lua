-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- size: 100x30
-- ext: git
-- The selected untracked file has an add marker before staging starts.

local t = ned.test
t.scheme "ned-adv360"
local dir = t.git.fixture("demo")
t.file(dir .. "/src/new.rs", "fn example() {}\n")
t.open(dir .. "/a.txt")
t.keys "C-x g"
t.ok(t.git.wait(20000))
t.keys "C-x 1 M-2"
t.ok(t.git.wait(20000))
local at = assert(("\n" .. t.buffer("demo")):find("\nsrc/new.rs\n", 1, true)) - 1
t.lua(("ned.view.current():set_selections({%d})"):format(at))
t.settle()
t.ok(t.screen():find("⊕ src/new.rs", 1, true), t.screen())
return dir
