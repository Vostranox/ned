-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Dragging resizes windows only along visible dividers and respects minimum sizes and overlays.
-- ext: pointer

local t = ned.test
t.scheme "ned-adv360"
t.type "hello"
t.keys "C-x 3 C-x o C-x 2"
t.settle()

-- With 8 × 20 px cells, the divider occupies the preceding cell's last pixel.
local CW, CH = 8, 20
local function cells(n)
  return t.lua(("return ned.window.list()[%d]:geometry()"):format(n))
end
local left, upper = cells(1), cells(2)
t.eq(left.cols, 40, "two columns")
local column = (left.col + left.cols) * CW - 1

t.eq(t.pointer { kind = "move", x = column, y = 100 }, "col-resize", "over the column divider")
t.eq(t.pointer { kind = "move", x = column - 3, y = 100 }, "col-resize", "three pixels beside it")
t.eq(t.pointer { kind = "move", x = column - 8, y = 100 }, "text", "further off: the text")

t.pointer { kind = "press", x = column, y = 100 }
t.pointer { kind = "move", x = 45 * CW - 1, y = 100 }
t.eq(cells(1).cols, 45, "the boundary follows the pointer")
t.pointer { kind = "move", x = 300, y = 100 }
t.eq(cells(1).cols, 38, "to the nearest cell line")
t.pointer { kind = "release", x = 300, y = 100 }
t.eq(cells(2).cols, 42, "the right windows take the rest")
t.eq(cells(2).rows, upper.rows, "and keep their rows")
t.eq(cells(3).col, 38)

upper = cells(2)
local row = (upper.row + upper.rows) * CH - 1
local x = (upper.col + 4) * CW
t.eq(t.pointer { kind = "move", x = x, y = row }, "row-resize", "over the row divider")
t.pointer { kind = "press", x = x, y = row }
t.pointer { kind = "move", x = x, y = row + 3 * CH }
t.pointer { kind = "release", x = x, y = row + 3 * CH }
t.eq(cells(2).rows, upper.rows + 3, "the upper window grew by three rows")
t.eq(cells(3).row, upper.row + upper.rows + 3, "the lower one starts lower")
t.eq(cells(1).rows, left.rows, "the left window keeps its rows")

x = (upper.col + upper.cols) * CW + 3
row = row + 3 * CH
t.eq(t.pointer { kind = "move", x = x, y = row }, "row-resize", "the right tip")
t.pointer { kind = "press", x = x, y = row }
t.pointer { kind = "move", x = x, y = row - CH }
t.pointer { kind = "release", x = x, y = row - CH }
t.eq(cells(2).rows, upper.rows + 2, "dragging from the right edge")
column = 38 * CW - 1
t.eq(t.pointer { kind = "move", x = column, y = -4 }, "col-resize", "the top tip")
t.pointer { kind = "press", x = column, y = -4 }
t.pointer { kind = "move", x = column + CW, y = -4 }
t.pointer { kind = "release", x = column + CW, y = -4 }
t.eq(cells(1).cols, 39, "dragging from the top edge")

t.pointer { kind = "press", x = 39 * CW - 1, y = 100 }
t.pointer { kind = "move", x = 0, y = 100 }
t.pointer { kind = "release", x = 0, y = 100 }
t.eq(cells(1).cols, 4, "the least width")

t.keys "C-x 1"
t.keys "C-x 3"
t.settle()
t.pointer { kind = "press", x = 40 * CW + 3 * CW + 4 + CW * 2, y = 10 }
t.pointer { kind = "release", x = 40 * CW + 3 * CW + 4 + CW * 2, y = 10 }
t.eq(t.lua "return ned.window.current():geometry().col", 40, "the right window is selected")
t.eq(cells(1).cols, 40, "nothing was dragged")

local bottom = cells(1)
t.click { x = 100, y = (bottom.row + bottom.rows) * CH + 5 }
t.eq(cells(1).rows, bottom.rows, "a press on the bar resizes nothing")

local boundary = 40 * CW - 1
local function drag_at(y, why)
  t.pointer { kind = "press", x = boundary, y = y }
  t.pointer { kind = "move", x = 60 * CW, y = y }
  t.pointer { kind = "release", x = 60 * CW, y = y }
  t.eq(cells(1).cols, 40, why)
end
-- The divider ends above the mode line, which is taller than a text row.
local bar
for y = (bottom.row + bottom.rows) * CH, (bottom.row + bottom.rows + 2) * CH, 2 do
  if t.pointer { kind = "move", x = boundary, y = y } == "arrow" then
    bar = y
    break
  end
end
t.ok(bar ~= nil, "the divider ends at the bar")
drag_at(bar + 6, "a press on the bar at the boundary's column resizes nothing")
drag_at(24 * CH - 10, "nor one in the echo area")

local lines = {}
for i = 1, 6 do
  lines[i] = "line " .. i
end
t.file("guide.txt", table.concat(lines, "\n") .. "\n")
t.lua [[ scratch = ned.buffer.current() ]]
t.open "guide.txt"
t.lua [[
  guide = ned.buffer.current()
  ned.mode.set("help-page", guide)
  ned.window.current():set_buffer(scratch)
  ned.display_buffer(guide)
]]
t.settle()
local function popup()
  return t.lua [[
    for _, v in ipairs(ned.view.list()) do
      if v.role == "popup" then
        return v:geometry()
      end
    end
  ]]
end
local shown, above = popup(), cells(1)
t.eq(above.row + above.rows, shown.row, "the popup is under the windows")
local edge = shown.row * CH - 1
t.eq(t.pointer { kind = "move", x = 100, y = edge }, "row-resize", "over the popup's divider")
t.pointer { kind = "press", x = 100, y = edge }
t.pointer { kind = "move", x = 100, y = edge - 2 * CH }
t.pointer { kind = "release", x = 100, y = edge - 2 * CH }
t.settle()
t.eq(popup().rows, shown.rows + 2, "the popup grew by two rows")
t.eq(cells(1).rows, above.rows - 2, "the windows above gave them")
t.lua [[ guide.read_only = false; guide:insert(0, ("more\n"):rep(8)) ]]
t.settle()
t.eq(popup().rows, shown.rows + 2, "the popup keeps the rows the pointer gave it")

local inside = (popup().row + 1) * CH + 5
t.eq(t.pointer { kind = "move", x = boundary, y = inside }, "arrow", "the popup's text, no divider")
drag_at(inside, "a press in the popup at the boundary's column resizes nothing")

t.lua [[ ned.opt.prompt.layout = "float" ]]
t.keys "M-%"
t.settle()
local card
for row = 0, 12 do
  if t.pointer { kind = "move", x = boundary, y = row * CH + 10 } ~= "col-resize" then
    card = row * CH + 10
    break
  end
end
t.ok(card ~= nil, "the card covers the boundary's column")
drag_at(card, "a press in the card at the boundary's column resizes nothing")
t.keys "C-g"
