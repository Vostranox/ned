-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox
-- ext: term, proc

-- An empty prompt and no Readline or integration escapes leave the PTY silent on return.
local t = ned.test
t.scheme "ned-adv360"
if t.windows or t.term.engine() ~= "ghostty" then return end
local bash = t.which("bash")
if not bash then return end
t.file("ready", "cat is reading\n")
local name = t.lua(([[
  ned.env.set("PS1", "ready> ")
  ned.opt.terminal.shell = %q
  ned.opt.terminal.shell_integration = false
  ned.opt.terminal.passthrough_programs = { "cat" }
  term = ned.terminal.open { placement = "window" }
  return term:buffer().name
]]):format(t.command_line { bash, "--noprofile", "--norc", "--noediting" }))
t.ok(t.term.wait_screen(name, "ready>", 10000))

local function wait_for(state, activity)
  for _ = 1, 500 do
    t.advance(250)
    if t.lua [[ return term:state() ]] == state and t.lua [[ return term:activity().state ]] == activity then
      return
    end
    t.term.wait_screen(name, "\0", 20)
  end
  local got = t.lua [[ return term:state() .. " and " .. term:activity().state ]]
  error("waiting for " .. state .. " and " .. activity .. ", got " .. got .. "\n" .. t.screen())
end

t.lua [[ term:send_text("PS1=; cat ready -"); term:send_keys("RET") ]]
t.ok(t.term.wait_screen(name, "cat is reading", 10000))
wait_for("passthrough", "running")
t.advance(1100)
t.settle()
t.lua [[ term:send_keys("C-d") ]]
wait_for("char", "finished")
