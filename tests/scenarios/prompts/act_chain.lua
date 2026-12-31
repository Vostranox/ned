-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: pointer

local t = ned.test
t.scheme "ned-adv360"
t.lua [[ ned.opt.prompt.layout = "list" ]]
t.open(t.file("agents.lua", ""))
t.open(t.file("notes.txt", ""))

local function act_row()
  t.eq(t.lua "return ned.frame.current().echo_rows", 1, "Act keeps the echo area to one row")
  return t.screen():match("([^\n]*)\n*$")
end

t.keys "C-x b"
t.settle()
t.keys "C-."
t.settle()
t.eq(act_row(), "Switch to › Act on buffer ‘agents.lua’   C-h actions", "Act names the switcher")

-- As the window narrows the hint goes first, then the name of the switcher.
t.resize(44, 24)
t.eq(act_row(), "Switch to › Act on buffer ‘agents.lua’", "the chain has priority over the hint")
t.resize(36, 24)
t.eq(act_row(), "… › Act on buffer ‘agents.lua’", "the question stays whole")
t.keys "C-g C-g"
