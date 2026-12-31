-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- A major mode is what a file is: every buffer has exactly one.
-- This one is for to-do lists. In a file such as home.todo, C-c C-c ticks a line off:
--   [ ] water the plants
--   [x] call the bank

ned.mode.define_major("todo", {
  parent = "text",       -- starts with everything text files have
  lighter = "Todo",      -- its name on the mode line
  doc = "A to-do list with one task on each line.",
  files = { "*.todo" },
  options = { ["ui.word_wrap"] = true },
  keymap = { ["C-c C-c"] = "todo.toggle" },
})

ned.command.define("todo.toggle", {
  doc = "In a to-do list: tick this line off, or open it again.",
  modes = { "todo" },
  run = function(cx)
    local n = cx.buffer:line_col(cx.view:selections()[1].head).line
    local mark = cx.buffer:line(n):match("^%[([ x])%]")
    if not mark then
      ned.user_error("No [ ] at the start of this line")
    end
    cx.buffer:replace({ line = n, col = 1 }, { line = n, col = 2 }, mark == " " and "x" or " ")
  end,
})
