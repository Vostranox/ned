-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: term

local t = ned.test
t.scheme "emacs"
t.file("notes/.project", "")
local file = t.file("notes/a.txt", "one\n")
t.open(file)
t.lua [[
  ned.opt.modeline.icons = false
  ned.opt.modeline.path = "name"
]]

local function starts(prefix)
  local bar = t.lua "return ned.modeline.format()"
  t.eq(bar:sub(1, #prefix), prefix, bar)
end

-- Plain Emacs has no indicator of its own. Check buffers that explicitly enter each state too.
starts " a.txt"
t.lua [[ ned.modal.enter("insert") ]]
starts " a.txt"
t.lua [[ ned.opt.modeline.show_state = "always" ]]
starts " I  a.txt"
t.lua(([[
  ned.opt.modeline.show_state = "auto"
  ned.dir.open(%q)
]]):format(file:match("^(.*)/a%.txt$")))
t.settle()
t.eq(t.lua "return ned.mode.current()", "dir")
local name = t.lua "return ned.buffer.current().name"
starts(" " .. name)
t.lua [[ ned.modal.enter("special") ]]
starts(" " .. name)
t.lua [[ ned.opt.modeline.show_state = "always" ]]
starts(" S  " .. name)
t.lua [[ ned.opt.modeline.show_state = "auto" ]]

-- A finished command leaves its terminal in copy state with its exit status.
local cmd = t.script("exit 1", "exit 1")
local term = t.lua(([[
  return ned.terminal.open { name = "job", cmd = %s, placement = "window" }:buffer().name
]]):format(t.source(cmd)))
t.ok(t.term.wait_exit(term, 10000), "the command finished")
t.eq(t.lua "return ned.modal.current()", "copy")
starts(" N ✗ 1  " .. term)
t.lua [[ ned.opt.modeline.show_state = "never" ]]
starts(" ✗ 1  " .. term)
