-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: term, proc

local t = ned.test
t.scheme "ned-adv360"
if t.windows or t.term.engine() ~= "ghostty" then return end
local name = t.lua(([[
  ned.opt.terminal.passthrough_programs = { "cat" }
  ned.opt.terminal.program_keys = {}
  term = ned.terminal.open { cmd = %s, placement = "window" }
  return term:buffer().name
]]):format(t.source(t.shell("ready> "))))
t.ok(t.term.wait_screen(name, "ready>", 10000))
t.lua [[ term:send_text("cat"); term:send_keys("RET") ]]
local function wait_for(condition)
  for _ = 1, 100 do
    t.advance(250)
    if t.lua("return " .. condition) then return end
    t.term.wait_screen(name, "\0", 20)
  end
  error(condition .. "\n" .. t.screen())
end
wait_for([[term:state() == "passthrough"]])
t.keys "<f12>"
t.lua [[
  ned.opt.terminal.passthrough_programs = {}
  ned.opt.terminal.program_keys = { "cat M-m M-, <f12>" }
]]
wait_for([[term:state() == "char"]])
for _, key in ipairs { "M-m", "M-,", "<f12>" } do
  t.eq(t.lua(("return ned.keymap.lookup(%q).cmd"):format(key)), "terminal.send_typed", key)
end
t.term.type "C-c"
