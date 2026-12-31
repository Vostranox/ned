-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: term, api
-- The same program switches screens without changing its PID or finishing a command.

local t = ned.test
t.scheme "ned-adv360"
if t.term.engine() ~= "ghostty" then return end
t.resize(150, 28)
t.open(t.file("work/main.txt", "source\n"))
local child = t.script(
  [[printf '\033[?1049hEDITOR'; read x; printf '\033[?1049lBUILDING'; read x; exit 7]],
  [==[
    [Console]::Write("$([char]27)[?1049hEDITOR")
    $null = [Console]::ReadLine()
    [Console]::Write("$([char]27)[?1049lBUILDING")
    $null = [Console]::ReadLine()
    exit 7
  ]==])
t.lua(([[
  ned.opt.picker.preview = "right"
  ned.opt.side.width = 46
  local argv = %s
  editor = ned.terminal.open { name = "editor", cmd = argv, placement = "window" }
  ned.spawn(function()
    agent = ned.agents.start { kind = "claude", argv = argv, placement = "hidden", wait = false }
  end)
]]):format(t.source(child)))
t.settle()
t.ok(t.term.wait_screen("editor", "EDITOR", 10000))
local name = t.lua "return agent:buffer().name"
t.ok(t.term.wait_screen(name, "EDITOR", 10000))
t.lua [[ agent:report { state = "working" } ]]

local function run(cmd)
  t.lua(([[ ned.spawn(function() ned.command.run(%q) end) ]]):format(cmd))
  t.settle()
end

t.eq(t.lua [[ return editor:activity().state ]], "running", "the editor still owns its job")
run "buffer.kill_current"
t.ok(t.api.wait_screen("kill it?", 10000), t.screen())
t.keys "n"

run "live.side_focus"
-- The PTY can show its new contents before the core receives the output event.
t.ok(t.api.wait_screen("○", 10000), t.screen())
local program = t.windows and "powershell" or "sh"
local function interactive()
  local screen = t.screen():lower()
  t.ok(not screen:find("running", 1, true), screen)
  t.ok(screen:match("○[^\n]*editor +" .. program), screen)
  -- Live can show the terminal title between the agent's name and its state.
  t.ok(screen:match(name:lower() .. "[^\n]- working"), screen)
end
interactive()
run "buffer.switch"
t.keys "t SPC"
t.settle()
t.ok(t.screen():lower():find("○ editor " .. program, 1, true), t.screen())
t.keys "C-g"
for _, cmd in ipairs { "terminal.switch", "live.switch" } do
  run(cmd)
  interactive()
  local screen = t.screen():lower()
  t.ok(screen:find("○ editor " .. program, 1, true), screen)
  local glyph = screen:match("\n(%S+) " .. name:lower() .. " working")
  t.ok(glyph and ("⠋⠙⠹⠸⠼⠴⠦⠧"):find(glyph, 1, true), screen)
  if cmd == "terminal.switch" then t.keys "C-g" end
end
t.eq(t.lua [[ return agent:state() ]], "working")
t.lua [[ editor:send_keys("RET") ]]
t.ok(t.term.wait_screen("editor", "BUILDING", 10000))
t.ok(t.api.wait_screen("running", 10000), t.screen())
t.settle()
local function both(label)
  local screen = t.screen()
  local _, count = screen:gsub("editor[^\n]-" .. label, "")
  t.eq(count, 2, screen)
end
both("running")
t.lua [[ editor:send_keys("RET") ]]
t.ok(t.term.wait_exit("editor", 10000))
t.settle()
both("exit 7")
t.keys "C-g"
t.lua [[ agent:kill() ]]
