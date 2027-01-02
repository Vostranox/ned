-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox
-- ext: term, proc

local t = ned.test
t.scheme "ned-adv360"
if t.windows or t.term.engine() ~= "ghostty" then return end
t.file("start-cat", [[
echo "waiting-$1"
while [ ! -f "go-$1" ]; do sleep .02; done
exec cat
]])
local name = t.lua(([[
  ned.opt.terminal.passthrough_programs = { "cat" }
  ned.opt.terminal.program_keys = {}
  term = ned.terminal.open { cmd = %s, placement = "window" }
  return term:buffer().name
]]):format(t.source(t.shell("ready> "))))
t.ok(t.term.wait_screen(name, "ready>", 10000))
local function wait_for(condition)
  for _ = 1, 500 do
    t.advance(250)
    if t.lua("return " .. condition) then return end
    t.term.wait_screen(name, "\0", 20)
  end
  error(condition .. "\n" .. t.screen())
end

local function start_launcher(run)
  t.lua(('term:send_text("sh start-cat %d"); term:send_keys("RET")'):format(run))
  t.ok(t.term.wait_screen(name, "waiting-" .. run, 10000), "the launcher is waiting")
  wait_for(('(term:activity().command or ""):find("start-cat %d", 1, true)'):format(run))
end

-- Finish the checks triggered by the shell's output before it silently becomes cat.
local function quiet_cat(run)
  start_launcher(run)
  t.advance(1100)
  t.settle()
  t.eq(t.lua [[ return term:state() ]], "char")
  t.eq(t.lua [[ return ned.keymap.lookup("<f12>").cmd ]], "terminal.passthrough_toggle")
  t.file("go-" .. run, "")
end

quiet_cat(1)
wait_for([[term:state() == "passthrough"]])
t.keys "<f12>"
t.advance(1100)
t.eq(t.lua [[ return term:state() ]], "char", "a later sample respects the manual toggle")
t.lua [[
  ned.opt.terminal.passthrough_programs = {}
  ned.opt.terminal.program_keys = { "cat M-m M-, <f12>" }
]]
wait_for([[term:state() == "char"]])
for _, key in ipairs { "M-m", "M-,", "<f12>" } do
  t.eq(t.lua(("return ned.keymap.lookup(%q).cmd"):format(key)), "terminal.send_typed", key)
end
t.lua [[ term:send_keys("C-d") ]]
t.ok(t.term.wait_screen(name, "\nready>", 10000), "the shell returned after cat")
quiet_cat(2)
wait_for([[ned.keymap.lookup("<f12>").cmd == "terminal.send_typed"]])
t.eq(t.lua [[ return term:state() ]], "char", "program keys work without passthrough")
t.lua [[ term:send_keys("C-d") ]]
wait_for([[ned.keymap.lookup("<f12>").cmd == "terminal.passthrough_toggle"]])

-- exec keeps the PID and passthrough, but the mode line must name the new program.
t.lua [[
  ned.opt.terminal.program_keys = {}
  ned.opt.terminal.passthrough_programs = { "sh", "cat" }
]]
start_launcher(3)
wait_for([[ned.modeline.format():find("P sh", 1, true)]])
t.file("go-3", "")
wait_for([[(term:activity().command or ""):match("cat$")]])
wait_for([[ned.modeline.format():find("P cat", 1, true)]])
t.eq(t.lua [[ return term:state() ]], "passthrough", "cat keeps the launcher's passthrough")
t.term.type "C-c"
