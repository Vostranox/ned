-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Compiler errors in terminal scrollback still point to the right source after reflow.

local t = ned.test
t.scheme "ned-adv360"
if t.term.engine() ~= "ghostty" then
  print("terminal-copy/loci-reflow: this build has no terminal engine")
  return
end
local lines = {}
for i = 1, 80 do
  lines[i] = ("    let value_%02d = %d;"):format(i, i)
end
t.file("src/lib.rs", table.concat(lines, "\n") .. "\n")
local name = t.lua(([[
  return ned.terminal.open {
    cmd = %s,
    name = "build", placement = "window",
  }:buffer().name
]]):format(t.source(t.script("i=1; while [ $i -le 8 ]; do " ..
        "printf 'error[E0425]: cannot find value `x%d` in this scope\\n --> src/lib.rs:%d:9\\n  |\\n\\n\\n' $i $((i * 9)); " ..
        "i=$((i+1)); done; echo done-build; read x",
  [==[1..8 | ForEach-Object { "error[E0425]: cannot find value ``x$_`` in this scope"; " --> src/lib.rs:$($_ * 9):9"; '  |'; ''; '' }; 'done-build'; [void][Console]::ReadLine()]==]))))
t.ok(t.term.wait_screen(name, "done-build", 10000), "the build printed its errors")
local function sleep(ms)
  t.term.wait_screen(name, "never shown", ms)
end
local function loci()
  return t.lua(([[
    local n = 0
    for it in ned.buffer.get(%q).items:iter() do
      if it.from ~= it.to then n = n + 1 end
    end
    return n
  ]]):format(name))
end
for _ = 1, 100 do
  if loci() == 8 then
    break
  end
  sleep(50)
end
t.eq(loci(), 8, "every error is a locus")

local function width()
  local widest = 0
  for line in t.term.screen(name):gmatch("[^\n]*") do
    widest = math.max(widest, #line)
  end
  return widest
end
t.ok(width() >= 50, "the errors' first lines fit the terminal's width")
t.lua [[
  -- The new window shows another buffer, so `M-g n` from it visits the errors there.
  ned.window.current():split("right"):set_buffer(ned.buffer.get("scratch"))
]]
for _ = 1, 200 do
  if width() < 50 and loci() == 8 then
    break
  end
  sleep(50)
end
t.ok(width() < 50, "the split narrowed the terminal and the errors' first lines wrapped")
t.eq(loci(), 8, "every error is still a locus after the reflow")

t.keys "C-d"
local function at()
  return t.lua [[
    local w = ned.window.current()
    local p = w.buffer:line_col(w:selections()[1].head)
    return ("%s %d:%d"):format(w.buffer.name, p.line, p.col)
  ]]
end
for i = 1, 8 do
  t.keys "M-g n"
  t.eq(at(), ("lib.rs %d:8"):format(i * 9), ("error %d"):format(i))
end
