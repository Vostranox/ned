-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Killing a terminal buffer stops its process group even when the program ignores HUP and TERM.

local t = ned.test
t.area_keys()
local name = t.lua(([[
  return ned.terminal.open {
    cmd = %s, name = "stubborn",
  }:buffer().name
]]):format(t.source(t.script("trap '' HUP TERM; printf started; while :; do sleep 1; done",
  [==[[Console]::TreatControlCAsInput = $true; [Console]::Write('started'); while ($true) { Start-Sleep 1 }]==]))))
local pid = t.term.pid(name)
t.ok(t.term.group_alive(pid), "the program runs")
if t.term.engine() == "ghostty" then
  t.ok(t.term.wait_screen(name, "started", 10000), "and has set its traps")
end
t.lua [[ ned.terminal.list()[1]:kill() ]]
t.eq(t.lua(("return ned.buffer.get(%q)"):format(name)), nil, "the buffer is gone")
t.ok(t.term.wait_gone(pid, 5000), "and so is every process of its group")
