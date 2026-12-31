-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: term, clip

local t = ned.test
t.scheme "emacs"
if t.term.engine() ~= "ghostty" then return end
local marks = "\\e]133;A\\a$ \\e]133;B\\aecho output\\r\\n\\e]133;C\\aoutput\\r\\n\\e]133;D;0\\a"
local name = t.lua(([[
  term = ned.terminal.open { cmd = %s, name = "args", placement = "window" }
  return term:buffer().name
]]):format(t.source(t.recorder(t.file("keys", ""), marks))))
t.ok(t.term.wait_screen(name, "ready", 10000))
t.keys "M-m t y"
t.ext("clip", "wait_for", "output")
t.ext("clip", "copy_elsewhere", "before")
local windows = t.lua [[ return #ned.window.list() ]]
for _, arg in ipairs { "", "wrong", false } do
  for _, name in ipairs { "terminal.copy_output", "terminal.copy_select", "terminal.split" } do
    t.lua(([[ ned.spawn(function() pcall(ned.command.run, %q, {%s}) end) ]]):format(name, ("%q"):format(arg)))
    t.settle()
    t.eq(t.ext("clip", "clipboard"), "before", name)
    t.eq(t.lua [[ return term:state() ]], "char", name)
    t.eq(t.lua [[ return #ned.window.list() ]], windows, name)
  end
end
