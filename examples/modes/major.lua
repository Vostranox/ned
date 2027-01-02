-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox

-- Every buffer has one major mode. In a file such as home.todo, C-c C-c toggles a task.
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
  doc = "Toggle the task at the primary cursor.",
  modes = { "todo" },
  flags = { "requires_writable" },
  run = function(cx)
    local n
    for _, sel in ipairs(cx.view:selections()) do
      if sel.primary then
        n = cx.buffer:line_col(sel.head).line
        break
      end
    end
    local mark = cx.buffer:line(n):match("^%[([ x])%]")
    if not mark then
      ned.user_error("No [ ] at the start of this line")
    end
    cx.buffer:replace({ line = n, col = 1 }, { line = n, col = 2 }, mark == " " and "x" or " ")
  end,
})
