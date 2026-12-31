-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: term, pointer

-- Clicking an entry moves the panel cursor to its name and visits it.
local t = ned.test
t.scheme "ned-adv360"
local dir = t.file("tree/a.txt", "alpha\n"):match("^(.*)/a%.txt$")
t.file("tree/b.txt", "beta\n")
t.file("tree/sub/inner.txt", "inner\n")
t.open(dir .. "/a.txt")
t.lua [[ ned.opt.project.root_markers = {} ]]
local function run(cmd)
  t.lua(([[ned.spawn(function() ned.command.run(%q) end)]]):format(cmd))
  t.settle()
end
local function current()
  return t.lua [[ return ned.window.current().buffer.name ]]
end
-- Window-relative cells include the Files header. Live starts at its first buffer line.
local function cell(name, text, offset)
  local xy = t.lua(([[
    local w = ned.window.side("left")
    local b = w.buffer
    for n = 1, b:line_count() do
      local at = b:line(n):find(%q, 1, true)
      if at then
        local x, y = w:xy_of(b:pos { line = n, col = at - 1, unit = "byte" })
        if x and y then return { x, y } end
      end
    end
  ]]):format(text))
  assert(xy, "no visible " .. text .. " in " .. name .. ":\n" .. t.screen())
  local header = name == "Live" and 0 or 1
  return { buffer = name, col = xy[1] + (offset or 0), row = xy[2] + header }
end
local function panel_point()
  return t.lua [[
    local w = ned.window.side("left")
    local head = w:selections()[1].head
    local col = w:xy_of(head)
    return { line = w.buffer:line(w.buffer:line_col(head).line), col = col, head = head }
  ]]
end
local function on_name(text, col)
  local point = panel_point()
  t.ok(point.line:find(text, 1, true), "panel cursor on " .. text .. ": " .. point.line)
  t.eq(point.col, col, "panel cursor at the start of the name")
end

run "dir.side"
local files = current()
run "dir.side_focus"
t.eq(current(), "a.txt")
local name_col = cell(files, "b.txt").col
on_name("a.txt", name_col)
-- Click beyond the name. With file following off, only the click can move the tree cursor.
t.lua [[ ned.opt.dir.side_follow = false ]]
local file = cell(files, "b.txt", 8)
file.kind = "press"
t.pointer(file)
on_name("b.txt", name_col)
file.kind = "release"
t.pointer(file)
t.settle()
t.eq(current(), "b.txt", "one click opened the file in the editor")
on_name("b.txt", name_col)

local sub = cell(files, "sub")
t.click(sub)
t.settle()
t.eq(current(), files, "expanding a directory kept focus in the tree")
on_name("sub", sub.col)
t.ok(t.buffer(files):find("inner.txt", 1, true), "sub expanded")
sub.clicks = 2
t.click(sub)
t.settle()
t.ok(t.buffer(files):find("inner.txt", 1, true), "the second press of a double click kept sub open")
t.click(cell(files, "sub"))
t.settle()
t.ok(not t.buffer(files):find("inner.txt", 1, true), "another single click folded sub")
on_name("sub", sub.col)

run "dir.side_focus"
local before = panel_point().head
t.click { buffer = files, col = 2, row = 12 }
t.settle()
t.eq(current(), files, "a click below the rows focused the tree")
t.eq(panel_point().head, before, "point stayed")
local header = { buffer = files, col = 3, row = 0 }
t.click(header)
t.ok(not t.screen():find("a.txt", 1, true), "the Files header folded the tree")
header.clicks = 2
t.click(header)
t.ok(not t.screen():find("a.txt", 1, true), "the second press kept Files folded")
header.clicks = 1
t.click(header)
t.ok(t.screen():find("a.txt", 1, true), "the Files header unfolded the tree")
run "dir.side"

if t.term.engine() ~= "ghostty" then return end
t.lua [[
  for _, name in ipairs { "first", "second" } do
    ned.terminal.open { name = name, cmd = { "sleep", "600" }, placement = "hidden" }
  end
]]
t.settle()
t.lua(([[ ned.spawn(function()
  agent = ned.agents.start { kind = "claude", argv = { "sleep", "600" }, cwd = %q, placement = "hidden", wait = false }
end) ]]):format(dir))
t.settle()
local agent = t.lua [[ return agent:buffer().name ]]
run "live.side"
run "live.side_focus"
t.eq(current(), "b.txt", "the editor has focus")
local second = cell("Live", "second", 3)
t.click(second)
t.settle()
t.ok(current():find("second", 1, true), "one click visited the terminal: " .. current())
on_name("second", name_col)
second.clicks = 2
t.click(second)
t.settle()
t.ok(current():find("second", 1, true), "the terminal kept focus after the second press")
run "live.back"
t.eq(current(), "b.txt", "back from the visit")

t.click(cell("Live", agent))
t.settle()
t.eq(current(), agent, "one click visited the agent")
on_name(agent, name_col)
run "live.back"
t.eq(current(), "b.txt", "back from the agent")

run "live.side_focus"
run "list.first"
run "list.next"
t.keys "<backspace>"
t.settle()
t.click(cell("Live", "second"))
t.settle()
t.ok(current():find("second", 1, true), "visited from preview: " .. current())
on_name("second", name_col)
run "live.back"
t.eq(current(), "b.txt", "back from preview and visit")
local group = cell("Live", "Terminals")
group.button = "right"
t.click(group)
t.settle()
t.ok(not (t.echo() or ""):find("No live entry", 1, true), t.echo())
t.click(cell("Live", "Terminals"))
t.settle()
t.ok(not t.buffer("Live"):find("second", 1, true), "folded:\n" .. t.buffer("Live"))
t.eq(current(), "Live")
t.click(cell("Live", "Terminals"))
t.settle()
t.ok(t.buffer("Live"):find("second", 1, true), "unfolded:\n" .. t.buffer("Live"))
run "list.last"
run "live.side_focus"
local last = panel_point().head
t.click { buffer = "Live", col = 2, row = 12 }
t.settle()
t.eq(current(), "Live")
t.eq(panel_point().head, last, "point stayed")

run "dir.side"
t.eq(current(), files, "the tree focused")
local before = t.lua [[ local w = ned.window.list()[1]
  for _, v in ipairs(ned.window.list()) do if v.buffer.name == "b.txt" then w = v end end
  return { name = w.buffer.name, head = w:selections()[1].head } ]]
local row = t.lua [[ local b = ned.buffer.get("Live")
  for n = 1, b:line_count() do if b:line(n):find("second", 1, true) then return n - 1 end end ]]
t.click { buffer = "Live", row = row, col = 8 }
t.settle()
t.ok(current():find("second", 1, true), "visited from a click with the tree focused: " .. current())
run "live.back"
t.eq(current(), "b.txt", "back to the editor window, not to the tree")
t.eq(t.lua [[ return ned.window.current():selections()[1].head ]], before.head, "at its point")
