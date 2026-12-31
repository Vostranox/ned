-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

local t = ned.test
t.scheme "emacs"
t.file(".project", "")
t.file("src/deep.txt", "needle one\n")
t.file("second.txt", "needle two\n")
t.open(t.file("alpha.txt", ""))
t.open(t.file("main.txt", ""))

local function complete(keys, typed, tab)
  t.keys(keys)
  t.type(typed)
  t.settle()
  t.keys(tab or "TAB")
  t.settle()
  local input = t.lua [[ return ned.picker.session().input ]]
  t.keys "C-g"
  t.settle()
  return input
end

t.ok(complete("C-x C-f", "sr"):find("src/$"), "descend into a directory")
t.eq(complete("M-x", "file.sav"), "file.save")
t.eq(complete("C-x b", "alpha.t"), "alpha.txt")
t.eq(complete("C-x b", "alpha.t", "C-i"), "alpha.txt")

t.keys "C-h S"
t.settle()
t.eq(t.lua [[ return ned.keymap.lookup("TAB").cmd ]], "picker.chip_next")
t.eq(t.lua [[ return ned.keymap.lookup("<backtab>").cmd ]], "picker.chip_previous")
t.keys "C-g M-!"
t.settle()
t.eq(t.lua [[ return ned.keymap.lookup("TAB").cmd ]], "complete.at_point")
t.keys "C-g"
t.settle()

t.lua [[ ned.opt.prompt.layout = "list" ]]
t.keys "M-s r"
t.type "needle"
t.advance(300)
t.settle()
local function current()
  return t.lua [[ return ned.picker.session().current ]]
end
local first = current()
t.ok(first and first:find("needle"), "a grep result is selected")
for _, key in ipairs { "TAB", "C-i" } do
  t.keys(key)
  t.settle()
  t.eq(t.lua [[ return ned.picker.session().input ]], "needle")
  t.eq(current(), first, key)
end
t.keys "C-. E"
t.settle()
t.eq(t.lua [[ return ned.keymap.lookup("N").cmd ]], "list.next_file")
t.eq(t.lua [[ return ned.keymap.lookup("P").cmd ]], "list.previous_file")
t.keys "e"
t.settle()
t.keys "N P"
t.settle()
t.ok(t.lua [[ return ned.buffer.current():text():find("NP", 1, true) ~= nil ]])
t.keys "C-c C-k"
