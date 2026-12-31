-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Scrolling keeps point visible even when the first visible row starts partway through a wrapped line.

local t = ned.test
t.scheme "ned-adv360"

local function visit(name, words)
  local lines = {}
  for i = 1, 40 do
    lines[#lines + 1] = ("L%02d "):format(i) .. string.rep(("w%02d "):format(i), words)
  end
  t.file(name, table.concat(lines, "\n") .. "\n")
  t.keys "C-x C-f"
  t.type(name)
  t.keys "RET"
  t.settle()
  t.lua [[ ned.view.current():set_selections({ { head = 4 } }) ]]
end

local function top_row()
  return (t.screen():match("^[^\n]*") or "")
end

local function point_at()
  return t.lua [[
    local v = ned.view.current()
    local x, y = v:xy_of(v:selections()[1].head)
    return ("%s:%s"):format(x, y)
  ]]
end

local function scroll(rows)
  t.lua(("ned.view.current():scroll(%d)"):format(rows))
  t.settle()
end

local function scroll_down(times)
  local before = top_row()
  for i = 1, times do
    scroll(1)
    local now = top_row()
    t.ok(now ~= before, "step " .. i .. " scrolled")
    t.eq(point_at(), "4:0", "point on the top row in its column at step " .. i)
    before = now
  end
end

visit("long.md", 50)
scroll_down(30)
t.ok(top_row():find("L11", 1, true), "thirty rows of three-row lines: line 11 at the top")
for i = 1, 30 do
  scroll(-1)
  t.ok(point_at():match("^4:%d+$"), "point shown in its column at step " .. i .. " up")
end
t.ok(top_row():find("L01", 1, true), "back at the start")
t.ok(not point_at():match(":0$"), "point on the last row shown, not the first")

visit("short.md", 1)
scroll_down(6)
t.ok(top_row():find("L07", 1, true), "six one-row lines")
