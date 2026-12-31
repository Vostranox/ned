-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: proc

-- An Emacs editing session combines search, macro replay and saving across windows.

local t = ned.test
t.area_keys()
local path = t.file("project/notes.txt", "alpha\nbeta\ngamma\n")
t.file("project/todo.txt", "later\n")

local function text()
  return t.buffer "notes.txt"
end

t.open "project/todo.txt"
t.open "notes.txt"
t.eq(t.lua [[ return ned.buffer.current().name ]], "notes.txt", "the file prompt visited it")
t.keys "M->"
t.type "delta  "
t.keys "RET"
t.eq(text(), "alpha\nbeta\ngamma\ndelta\n", "RET stripped the line it left")

t.keys "M-<"
t.keys "C-s"
t.type "beta"
t.keys "RET C-a C-k C-k M-> C-y"
t.eq(text(), "alpha\ngamma\ndelta\nbeta\n", "beta moved to the end")

t.keys "M-<"
t.keys "M-%"
t.type "a"
t.keys "RET"
t.type "A"
t.keys "RET !"
t.eq(text(), "AlphA\ngAmmA\ndeltA\nbetA\n", "every a replaced")
t.keys "C-/"
t.eq(text(), "alpha\ngamma\ndelta\nbeta\n", "one undo takes the replacement back")

t.keys "M-<"
t.keys "<f3> C-a"
t.type "- "
t.keys "C-n <f4>"
t.keys "C-u 3 <f4>"
t.eq(text(), "- alpha\n- gamma\n- delta\n- beta\n", "the macro ran on every line")
t.keys "M-< C-e"
t.type "   "
t.eq(text(), "- alpha   \n- gamma\n- delta\n- beta\n", "blanks typed at a line's end")

t.keys "C-x 2 C-x o M-x"
t.type "buffer.switch"
t.keys "RET"
t.type "todo"
t.keys "RET C-x o"
local shown = t.lua [[
  local names = {}
  for _, w in ipairs(ned.window.list()) do names[#names + 1] = w.buffer.name end
  table.sort(names)
  return table.concat(names, " ")
]]
t.eq(shown, "notes.txt todo.txt", "both buffers shown")
t.eq(t.lua [[ return ned.buffer.current().name ]], "notes.txt")

t.keys "C-x C-s"
t.settle()
t.eq(t.lua [[ return ned.buffer.current().modified ]], false, "saved")
t.eq(t.proc.run("cat", path).stdout, "- alpha\n- gamma\n- delta\n- beta\n", "the file holds the cleaned-up text")

t.keys "M-x"
t.type "dir.open"
t.keys "RET RET"
t.settle()
local listing = t.lua [[ return ned.buffer.current():text() ]]
t.ok(listing:find(" notes.txt\n", 1, true) and listing:find(" todo.txt\n", 1, true), "dired lists both files")
