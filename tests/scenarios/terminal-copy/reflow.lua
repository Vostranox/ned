-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- A copy selection keeps its text through new output and reflow after a window split.

local t = ned.test
t.scheme "ned-adv360"
if t.term.engine() ~= "ghostty" then
  print("terminal-copy/reflow: this build has no terminal engine")
  return
end
local name = t.lua(([[
  return ned.terminal.open {
    cmd = %s,
    name = "reflow", placement = "window",
  }:buffer().name
]]):format(t.source(t.script("i=0; while [ $i -lt 30 ]; do printf 'long line %02d %s\\n' $i " ..
        "'................................................................'; i=$((i+1)); done; " ..
        "printf 'the selected words'; while read l; do echo \"echo $l\"; done",
  [==[0..29 | ForEach-Object { 'long line {0:00} {1}' -f $_, ('.' * 64) }; [Console]::Write('the selected words'); while ($null -ne ($l = [Console]::ReadLine())) { "echo $l" }]==]))))
t.ok(t.term.wait_screen(name, "the selected words", 10000), "the program printed")
local function sleep(ms)
  t.term.wait_screen(name, "never shown", ms)
end

t.keys "C-s C-r s e l e c t e d RET C-r t h e RET n o"
t.eq(t.lua [[ return ned.terminal.list()[1]:state() ]], "copy")

t.lua [[ ned.spawn(function()
  local term = ned.terminal.list()[1]
  term:send_keys("RET")
  for i = 1, 30 do term:send_text("more " .. i .. "\n") end
  _G.echoed = term:wait_output { text = "echo more 30", source = "all", timeout_ms = 10000 }
end) ]]
for _ = 1, 500 do
  if t.lua [[ return echoed ]] ~= nil then
    break
  end
  sleep(10)
end
t.eq(t.lua [[ return echoed ]], true, "output came below the pinned view")

t.keys "C-x 3"
local function widest()
  local most = 0
  for line in t.term.screen(name):gmatch("[^\n]*") do
    most = math.max(most, #line)
  end
  return most
end
for _ = 1, 500 do
  if widest() < 50 then
    break
  end
  sleep(10)
end
t.ok(widest() < 50, "the split narrowed the terminal and its long lines wrapped")
t.keys "l"
t.eq(t.lua [[ return (ned.kill.get(0)) ]], "the selected words", "the region kept its words")
