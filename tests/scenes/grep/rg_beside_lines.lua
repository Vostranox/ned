-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- size: 100x16

-- Grep and incremental search exports highlight the same match identically beside each other.

local t = ned.test
t.scheme "ned-adv360"
t.file("main.c", table.concat({
  '#include "raylib.h"',
  "",
  "int main(void)",
  "{",
  '    const char *hello = "hello";',
  "",
  "    SetTargetFPS(60);",
  '    InitWindow(hello, hello, "name");',
  "    CloseWindow();",
  "    return 0;",
  "}",
}, "\n") .. "\n")
local ok, err = t.config [[
  ned.picker.define {
    name = "grep", prompt = "Rg: ", sort = "store",
    source = ned.source.static { name = "grep", category = "location", items = {
      { text = 'main.c:8:    InitWindow(hello, hello, "name");', group = "main.c", file = "main.c", line = 8,
        col = 4, end_col = 7 },
    } },
  }
  ned.command.define("test.rg", { doc = "Search.", run = function() ned.picker.open("grep") end })
  ned.keymap.set("global", "<f5>", "test.rg")
  ned.keymap.set("prompt", "M-a", "prompt.export")
]]
t.ok(ok, err)
t.open "main.c"
t.keys "C-s"
t.type "ini"
t.keys "M-a"
t.settle()
-- Starting at / keeps the summary independent of the checkout path.
t.lua [[ ned.view.current():set_buffer(ned.buffer.create { name = "in-root", dir = "/" }) ]]
t.keys "<f5>"
t.type "ini"
t.keys "M-a"
t.settle()
t.lua [[
  for _, w in ipairs(ned.window.list()) do
    if w.buffer.name == "grep: ini" then w:select() end
  end
  ned.window.delete_others()
  ned.spawn(function() ned.command.run("window.split_right") end)
]]
t.settle()
t.lua [[ ned.window.list()[2]:set_buffer(ned.buffer.get("lines: ini")) ]]
t.settle()
t.ok(t.screen():find("InitWindow", 1, true), "both exports show the row")
