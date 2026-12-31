-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: term, pointer
-- A printing job ticks the panel and switcher while the agent stays selected.

local t = ned.test
t.scheme "ned-adv360"
if t.term.engine() ~= "ghostty" then return end
t.resize(150, 28)
local file = t.file("work/main.txt", "keep this selection\n")
t.open(file)
local build
if t.windows then
  t.file("work/build.cmd", [[@echo off
powershell.exe -NoProfile -Command "1..240 | ForEach-Object { [Console]::WriteLine('compiling-' + $_); Start-Sleep -Milliseconds 250 }"
]])
  build = { "cmd.exe", "/D", "/C", "build.cmd" }
else
  local recipe = "i=0; while [ $i -lt 240 ]; do i=$((i+1)); echo compiling-$i; sleep 0.25; done\n"
  if t.optional("make") then
    t.file("work/Makefile", "all:\n\t@" .. recipe:gsub("%$", "$$"))
    build = { "make" }
  else
    t.file("work/build", recipe)
    build = { "sh", "build" }
  end
end
local agent = t.script("echo CHECKING; read answer", "echo CHECKING; [Console]::ReadLine()")
t.lua(([[
  ned.opt.picker.preview = "right"
  ned.opt.side.width = 46
  edit = ned.view.current()
  source = edit.buffer
  edit:set_selections({{mark=0, head=9}}, {region="active"})
  build = ned.terminal.open { name = "build", cmd = %s, cwd = %q, placement = "hidden" }
  ned.spawn(function()
    agent = ned.agents.start { kind = "claude", argv = %s, placement = "hidden", wait = false }
  end)
]]):format(t.source(build), file:match("^(.*)[/\\]"), t.source(agent)))
t.settle()
local name = t.lua "return agent:buffer().name"
t.ok(t.term.wait_screen(name, "CHECKING", 10000))
t.ok(t.term.wait_screen("build", "compiling-", 10000))
t.lua [[ agent:report { state = "working" } ]]

local function run(cmd)
  t.lua(([[ ned.spawn(function() ned.command.run(%q) end) ]]):format(cmd))
  t.settle()
end

local function windows()
  return t.lua [[
    local rows = {}
    for _, view in ipairs(ned.view.list()) do
      local g, v, s = view:geometry(), view:visible_range(), view:selections()[1]
      rows[#rows+1] = table.concat({view.id, view.buffer.id, s.head, s.mark or "-",
        g and g.col or "-", g and g.row or "-", g and g.cols or "-", g and g.rows or "-",
        v and v.first_line or "-", v and v.last_line or "-"}, "/")
    end
    return table.concat(rows, " ")
  ]]
end

-- The first new line can arrive immediately. The next four take a full wall second.
local function wait_for_output()
  local last
  for n in t.term.screen("build"):gmatch("compiling%-(%d+)") do last = tonumber(n) end
  t.ok(last, "the build has output")
  t.ok(t.term.wait_screen("build", "compiling-" .. (last + 5), 10000), "the build keeps printing")
end

local function clocks(frame, picker)
  local times = {}
  for m, s in frame:gmatch(" build [^\n]-running[^\n]- (%d%d):(%d%d)") do
    times[#times+1] = tonumber(m) * 60 + tonumber(s)
  end
  -- Window rows precede float rows in the screen dump.
  t.eq(#times, picker and 2 or 1, frame)
  return times
end

local function fixed(frame)
  for _, glyph in ipairs { "⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧" } do
    frame = frame:gsub(glyph, "@")
  end
  return (frame:gsub("( build [^\n]-running[^\n]- )%d%d:%d%d", "%1mm:ss"))
end

run "live.side_focus"
run "list.first"
local version = t.lua [[ return ned.buffer.get("Live").version ]]
local function watch(cmd, ticks)
  run(cmd)
  local live = cmd == "live.switch"
  local initial = t.screen()
  local previous = clocks(initial, live)
  local before, views = fixed(initial), windows()
  t.eq(t.lua("return ned.picker.session().current"), name)
  t.ok(before:find("CHECKING") and before:find("@ " .. name .. " working", 1, true), before)
  local _, working = before:gsub("working", "")
  t.eq(working, 2, "the panel and picker both show the working agent")
  local picker = t.lua [[ return ned.buffer.get("picker").version ]]
  local layout, turned
  local spinner = initial:match("\n(%S+) build ")
  for i = 1, ticks do
    t.record_screens()
    t.record_rows()
    if live then wait_for_output() end
    t.advance(1000)
    t.settle()
    local frames, layouts = t.screens(), t.ext("pointer", "layouts")
    t.eq(#layouts, #frames)
    layout = layout or layouts[1]
    local latest = previous
    for j, frame in ipairs(frames) do
      local at = ("%s tick %d frame %d"):format(cmd, i, j)
      local times = clocks(frame, live)
      for k, time in ipairs(times) do t.ok(time >= latest[k], at .. " clock went backwards") end
      latest = times
      t.eq(fixed(frame), before, at)
      t.eq(layouts[j], layout, at .. " geometry, scroll, cursor, styles and preview")
      turned = turned or spinner ~= frame:match("\n(%S+) build ")
    end
    if live then
      t.ok(latest[1] > previous[1], "panel clock at tick " .. i)
      t.ok(latest[2] > previous[2], "picker clock at tick " .. i)
    end
    previous = latest
    t.eq(t.lua("return ned.picker.session().current"), name)
    t.eq(windows(), views, "selection, scroll, sizes and preview at tick " .. i)
    t.eq(t.lua [[ return ned.buffer.get("Live").version ]], version, "the panel keeps its rows")
  end
  if live then
    t.ok(spinner and turned, "the build spinner turned")
  else
    t.eq(t.lua [[ return ned.buffer.get("picker").version ]], picker, "no edits to identical rows")
  end
  t.keys "C-g"
end
watch("live.switch", 10)
watch("agents.switch", 2)

local function check_page()
  local selected = t.lua "return ned.picker.session().current"
  local before = fixed(t.screen())
  t.record_screens()
  t.record_rows()
  t.advance(1000)
  t.settle()
  t.eq(t.lua("return ned.picker.session().current"), selected)
  local frames, layouts = t.screens(), t.ext("pointer", "layouts")
  t.eq(#layouts, #frames)
  for i, frame in ipairs(frames) do
    t.eq(fixed(frame), before, selected .. " frame " .. i)
    t.eq(layouts[i], layouts[1], selected .. " layout " .. i)
  end
  t.keys "C-g"
end

-- A list preview borrows the build's window. The build should still sort last.
run "live.side"
t.lua [[
  edit:select()
  edit:set_buffer(build:buffer())
  ned.opt.prompt.command_layouts = { ["live.switch"] = { layout = "list", preview = true } }
]]
t.settle()
run "live.switch"
t.eq(t.lua("return ned.picker.session().current"), name)
t.ok(t.screen():find("CHECKING", 1, true), t.screen())
check_page()
t.lua [[ ned.opt.prompt.command_layouts = {}; edit:set_buffer(source) ]]

-- Return from the bottom of a longer list and leave the selection inside the scroll margins.
t.resize(150, 16)
for i = 1, 7 do
  local label = "done-" .. i
  local argv = t.windows and { "cmd.exe", "/D", "/C", "echo", label } or { "echo", label }
  t.lua(([[ ned.terminal.open { name = %q, cmd = %s, placement = "hidden" } ]]):format(label, t.source(argv)))
  t.ok(t.term.wait_exit(label, 10000))
end
run "live.switch"
for _ = 1, 8 do run "completion.next" end
for _ = 1, 3 do run "completion.previous" end
t.ok(t.lua("return ned.picker.session().current"):find("^done%-"))
check_page()
t.lua [[ agent:kill(); build:kill() ]]
