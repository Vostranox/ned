-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Folding selects the innermost block around point and uses the language's fold ranges.

local t = ned.test
t.area_keys()
t.config [[
  ned.keymap.set("global", "<f5>", "fold.toggle")
  ned.keymap.set("global", "<f6>", "fold.close_all")
  ned.keymap.set("global", "<f7>", "fold.open_all")
  ned.keymap.set("global", "<f8>", "fold.close")
  ned.keymap.set("global", "<f9>", "fold.open")
]]

local function folds()
  return t.lua [[
    local n = 0
    for _, d in ipairs(ned.decor.namespace("fold"):get(ned.buffer.current())) do
      if d.kind == "fold" then n = n + 1 end
    end
    return n ]]
end
local function decorations()
  return t.lua [[ return #ned.decor.namespace("fold"):get(ned.buffer.current()) ]]
end
local function put(line, col)
  t.lua(("local v = ned.view.current(); v:set_selections({ v.buffer:pos { line = %d, col = %d } })"):format(line, col))
end

t.open(t.file("lib.rs", "fn alpha() {\n    let x = 1;\n    if x > 0 {\n        x;\n    }\n}\n\nfn beta() {\n    2;\n}\n"))
t.settle()
put(4, 8)
t.keys "<f5>"
t.settle()
t.eq(folds(), 1, "the `if` block folded")
t.ok(t.screen():find("…", 1, true) ~= nil and t.screen():find("x;", 1, true) == nil, t.screen())
t.keys "<f5>"
t.settle()
t.eq(folds(), 0, "and opened")
t.ok(t.screen():find("x;", 1, true) ~= nil, t.screen())
t.keys "<f6>"
t.settle()
t.eq(folds(), 2, "the two functions")
t.ok(t.screen():find("let", 1, true) == nil and t.screen():find("beta", 1, true) ~= nil, t.screen())
t.keys "<f7>"
t.settle()
t.eq(folds(), 0)

t.open(t.file("branch.rs", "fn gamma(x: i32) {\n    if x > 0 {\n        aaa();\n    } else {\n        bbb();\n    }\n}\n"))
t.settle()
put(3, 8)
t.keys "<f8>"
t.settle()
t.eq(folds(), 1, "the `if` body folded")
local screen = t.screen()
t.ok(screen:find("aaa", 1, true) == nil and screen:find("else", 1, true) ~= nil
  and screen:find("bbb", 1, true) ~= nil, "the `} else {` line stays: " .. screen)
put(2, 4)
t.keys "<f8>"
t.settle()
t.eq(folds(), 1, "fold.close leaves a folded block folded")
t.keys "<f9>"
t.settle()
t.eq(folds(), 0, "fold.open opens it")
t.keys "<f9>"
t.settle()
t.eq(folds(), 0, "and leaves an open one open")
t.keys "<f8>"
t.settle()
t.eq(decorations(), 2, "a fold and its ` …`")
t.lua "local b = ned.buffer.current(); b:delete(b:pos { line = 2, col = 0 }, b:pos { line = 4, col = 0 })"
t.settle()
t.eq(decorations(), 0, "deleting the folded lines with their head takes the ` …` too")

t.open(t.file("blank.rs", "fn delta() {\n    one();\n\n    two();\n}\n"))
t.settle()
put(3, 0)
t.keys "<f5>"
t.settle()
t.eq(folds(), 1, "the block around a blank line")

t.open(t.file("imports.py", "import os\nimport sys\nimport re\nvalue = 1\n"))
t.settle()
put(1, 0)
t.keys "<f6>"
t.settle()
t.eq(folds(), 1, "consecutive imports fold together")
local imports = t.screen():gsub("·", " ")
t.ok(imports:find("import os", 1, true) and not imports:find("import sys", 1, true)
  and not imports:find("import re", 1, true) and imports:find("value = 1", 1, true), imports)

t.open(t.file("plan.org", "* One\nbody\n** Sub\nmore\n|---+---|\n* Two\nlast\n"))
t.settle()
put(1, 0)
t.keys "<f5>"
t.settle()
t.eq(folds(), 1, "the heading's subtree")
t.ok(t.screen():find("Sub", 1, true) == nil and t.screen():find("Two", 1, true) ~= nil, t.screen())
t.ok(t.screen():find("---", 1, true) == nil, "a subtree hides its last line, a rule too: " .. t.screen())

t.open(t.file("notes.txt", "a:\n  b\n  c\nd\n"))
t.settle()
put(1, 0)
t.keys "<f5>"
t.settle()
t.eq(folds(), 1, "an indentation block")
t.lua [[ ned.buffer.current():insert(0, "  ") ]]
t.settle()
t.eq(decorations(), 2, "the fold follows the indented heading")
put(1, 2)
t.keys "<f9>"
t.settle()
t.eq(decorations(), 0, "open still works when the heading and body have the same indent")

t.open(t.file("headings.txt", "A\n  B\n  first body\nD\n  second body\n"))
t.settle()
put(1, 0)
t.keys "<f6>"
t.settle()
t.eq(folds(), 2)
t.lua [[
  local b = ned.buffer.current()
  b:insert(2, "\n")
  b:insert(0, "  ")
]]
t.settle()
t.eq(decorations(), 4, "the first fold moved away from its marker")
put(1, 2)
t.keys "<f5>"
t.settle()
t.eq(decorations(), 2, "toggle removes just the first fold and its marker")
local opened = t.screen():gsub("·", " ")
t.ok(opened:find("first body", 1, true) and not opened:find("second body", 1, true), opened)

for index, part in ipairs { {3, 11}, {2, 3} } do
  t.open(t.file("half" .. index .. ".txt", "a:\n  b\n  c\nd\n"))
  t.settle()
  put(1, 0)
  t.keys "<f5>"
  t.settle()
  t.eq(decorations(), 2)
  t.lua(("ned.buffer.current():delete(%d, %d)"):format(part[1], part[2]))
  t.settle()
  t.eq(decorations(), 0, "deleting either half opens the fold and removes its marker")
end

for i, key in ipairs { "<delete>", "C-k" } do
  local name = ("closed%d.rs"):format(i)
  t.open(t.file(name, "fn f() {\n    hello();\n}\n"))
  t.settle()
  t.keys "<f8>"
  t.settle()
  t.keys "C-e"
  t.eq(folds(), 1)
  t.keys(key)
  t.type "X"
  t.settle()
  t.eq(t.buffer(name), "fn f() {X    hello();\n}\n", key)
  t.eq(decorations(), 0)
end

t.open(t.file("close.rs", "fn f() {\r\n    send();\r\n}\r\n"))
t.settle()
t.keys "<f8>"
t.settle()
t.keys "C-n DEL X"
t.settle()
t.expect_text("close.rs", "fn f() {\r\n    send();X}\r\n")
t.eq(decorations(), 0, "joining the closing brace reveals the edit")

for i, eol in ipairs { "\n", "\r\n" } do
  local name = ("end%d.org"):format(i)
  t.open(t.file(name, "* Task" .. eol .. "body" .. eol))
  t.settle()
  t.keys "<f8>"
  t.settle()
  t.eq(folds(), 1)
  t.keys "M-> DEL X"
  t.settle()
  t.expect_text(name, "* Task" .. eol .. "bodyX")
  t.eq(decorations(), 0)
end

t.open(t.file("row.rs", "fn f() {\n    a();\n    b();\n}\n"))
t.settle()
t.keys "<f8>"
t.settle()
t.lua [[ ned.buffer.current():delete(18,27) ]]
t.settle()
t.expect_text("row.rs", "fn f() {\n    a();\n}\n")
t.eq(folds(), 1, "the preceding newline still separates the closing brace")

t.open(t.file("plain.org", "* Task\nbody"))
t.settle()
t.keys "<f8>"
t.settle()
t.lua [[ ned.buffer.current():delete(10,11) ]]
t.settle()
t.eq(folds(), 1, "the last character was ordinary text")
