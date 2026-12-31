-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

local t = ned.test
if t.term.engine() ~= "ghostty" then return end

local cmd = t.script(
  "i=1; while [ $i -le 500 ]; do echo row$i; i=$((i+1)); done; printf ready; exec sleep 60",
  [[1..500 | ForEach-Object { "row$_" }; [Console]::Write('ready'); Start-Sleep 60]])
local name = t.lua(([[
  return ned.terminal.open { cmd = %s, name = "paging", placement = "window" }:buffer().name
]]):format(t.source(cmd)))
t.ok(t.term.wait_screen(name, "ready", 10000), "the terminal printed all 500 rows")

local function first(row, action)
  t.eq(t.term.screen(name):match("^[^\n]*"), "row" .. row, action)
end

local function point()
  return t.lua [[
    local w = ned.view.current()
    local p = w.buffer:line_col(w:selections()[1].head)
    return w.buffer:line(p.line) .. ":" .. p.col
  ]]
end

local function run(command, count)
  t.lua(([[
    ned.spawn(function() ned.command.run(%q, {}, {prefix = %s}) end)
  ]]):format(command, count or "nil"))
  t.settle()
end

-- The last screen ends with "ready" on the row after row500.
local _, height = t.term.screen(name):gsub("\n", "")
local tail, page = 502 - height, height - 2
for _, scheme in ipairs { "emacs", "ned-adv360" } do
  t.scheme(scheme)
  t.keys "M-m ["
  first(tail, scheme .. " enters copy state at the live screen")
  t.keys "<prior>"
  first(tail - page, "one page up")
  t.keys "M-v"
  first(tail - 2 * page, "two pages up")
  -- Point on the last row stays visible on the second row of the next page.
  t.keys "C-v"
  first(tail - page, "one page down with point unchanged")
  t.eq(point(), "row" .. (tail - page + 1) .. ":0", "point stays on the second row")
  t.lua [[ ned.view.current():set_buffer(ned.buffer.get("scratch")) ]]
  t.settle()
  t.lua(([[ ned.view.current():set_buffer(ned.buffer.get(%q)) ]]):format(name))
  t.settle()
  first(tail - page, "switching away and back preserves the top")
  run("view.recenter_cycle")
  first(tail - page + 1 - math.floor(height / 2), "point in the middle")
  t.keys "C-g"
  first(tail, "typing returns to the live screen")
  t.keys "M-m [ <next> <next>"
  t.expect_echo "End of buffer"
  first(tail, "paging stops at the last full screen")
  t.lua [[
    local w = ned.view.current()
    local last = w.buffer:len()
    w:set_selections({{head = last, mark = last - #"ready\n"}}, {region = "active"})
  ]]
  run("view.page_down", 4)
  run("terminal.copy_region")
  t.eq(t.lua [[ return (ned.kill.get(0)) ]], "ready\n", "a counted scroll at EOF keeps the last row")

  t.keys "M-m ["
  run("move.up", 400)
  t.eq(point(), "row101:5", "point keeps column five on a distant row")
  t.keys "C-g"
end

-- A direct view operation in a new split precedes its first command.
t.keys "M-m [ <prior> <prior> <next>"
t.term.watch_output(name)
t.lua [[ ned.view.current():split("right"):select() ]]
t.ok(t.term.wait_fitted(name, 10000), "the narrower terminal has reflowed")
t.lua [[ ned.view.current():recenter() ]]
t.settle()
local centred = tail - page + 1 - math.floor(height / 2)
first(centred, "the other window centres its point")
t.lua [[ ned.view.current():scroll(-2) ]]
t.settle()
first(centred - 2, "scrolling in the other window starts at the new top")
