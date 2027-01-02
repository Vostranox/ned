-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox

-- Revisiting replacements preserves undo history without applying a replacement twice.

local t = ned.test
t.area_keys()
t.config [[ ned.opt.regex.syntax = "python" ]]

local function set_text(text)
  t.lua(([[
    local b = ned.buffer.get("scratch")
    b:delete(0, b:len())
    b:insert(0, %q)
    ned.view.current():set_selections({ 0 })
  ]]):format(text))
end

local function point()
  return t.lua "return ned.window.current():selections()[1].head"
end

local function ask(keys, from, to)
  t.keys(keys)
  t.type(from)
  t.keys "RET"
  t.type(to)
  t.keys "RET"
  t.settle()
end

set_text "a a a"
ask("M-%", "a", "b")
t.keys "y y ^ ^ U"
t.expect_text("scratch", "a a a")
t.ok(t.screen():find("Undid 2 replacements", 1, true), t.screen())
t.eq(point(), 1, "at the first match")
t.keys "q"
t.expect_echo "Replaced 0 occurrences"

set_text "a a a"
ask("M-%", "a", "bb")
t.keys "y y ^ ^ u"
t.expect_text("scratch", "a bb a")
t.keys "u"
t.expect_text("scratch", "a a a")
t.eq(point(), 3, "at the match of the replacement undone")
t.keys "^"
t.eq(point(), 1, "the match passed over is behind it")
t.keys "y y y"
t.expect_text("scratch", "bb bb bb")
t.expect_echo "Replaced 3 occurrences"

for _, rest in ipairs { "y y", "!" } do
  set_text "a a a"
  ask("M-%", "a", "aa")
  t.keys("y y ^ ^ " .. rest)
  t.settle()
  t.expect_text("scratch", "aa aa aa")
  t.expect_echo "Replaced 3 occurrences"
end

for _, undo in ipairs { "u", "U" } do
  set_text "x x"
  ask("M-%", "x", "")
  t.keys "y"
  t.lua [[ned.buffer.get("scratch"):insert(0, "x")]]
  t.keys(undo)
  t.settle()
  t.expect_text("scratch", "x x")
  t.ok(t.screen():find("A replacement was edited since; it is not undone", 1, true), t.screen())
  t.keys "q"
  t.settle()
  set_text "x x"
  ask("M-%", "x", "")
  t.keys "y"
  t.lua [[local b = ned.buffer.get("scratch"); b:insert(b:len(), "z")]]
  t.keys(undo)
  t.settle()
  t.expect_text("scratch", "x xz")
  t.keys "q"
  t.settle()
end

set_text "x x x"
ask("M-%", "x", "")
t.keys "y y"
t.lua [[ned.buffer.get("scratch"):insert(0, "x")]]
t.keys "U"
t.settle()
t.expect_text("scratch", "x x x")
t.ok(t.screen():find("A replacement was edited since; it is not undone", 1, true), t.screen())
t.keys "q"

set_text "a x x"
ask("M-%", "x", "")
t.keys "y"
t.lua [[ned.buffer.get("scratch"):insert(0, "before ")]]
t.settle()
t.lua [[ned.buffer.get("scratch"):insert(9, "x")]]
t.settle()
t.lua [[ned.buffer.get("scratch"):delete(9, 10)]]
t.keys "u"
t.settle()
t.expect_text("scratch", "before a  x")
t.ok(t.screen():find("A replacement was edited since; it is not undone", 1, true), t.screen())
t.keys "q"

set_text "xxx"
ask("M-%", "x", "")
t.keys "y y U"
t.expect_text("scratch", "xxx")
t.keys "q"

for _, answer in ipairs { ".", "!" } do
  set_text "abx"
  ask("C-M-%", "(?>abc|a)b|(ab)", "[\\g<1>]")
  t.lua [[local b = ned.buffer.get("scratch"); b:delete(2, 3); b:insert(2, "c")]]
  t.keys(answer)
  t.settle()
  t.expect_text("scratch", "[ab]c")
end

set_text "foo foo"
ask("C-M-%", [[\bfoo\b]], "bar")
t.keys "n"
t.lua [[ned.buffer.get("scratch"):insert(0, "x")]]
t.keys "^ ."
t.settle()
t.expect_text("scratch", "xfoo bar")

set_text "xy y"
ask("C-M-%", [[x(?=y)|y]], "z")
t.keys "n y ^ ^ ."
t.settle()
t.expect_text("scratch", "xz z")

set_text "foo"
ask("C-M-%", "$", "-")
t.keys ", !"
t.settle()
t.expect_text("scratch", "foo-")
t.expect_echo "Replaced 1 occurrence"

local function change_view(selections)
  t.lua(("original:set_selections(%s)"):format(selections))
end
t.lua "original = ned.window.current()"
for _, command in ipairs { "replace.regexp", "replace.query_regexp" } do
  set_text "foo foo foo"
  t.lua [[original:set_selections({ { mark = 4, head = 7 } }, { region = "active" })]]
  t.lua(("ned.spawn(function() ned.command.run(%q) end)"):format(command))
  t.settle()
  t.ok(t.screen():find("in region", 1, true), t.screen())
  t.type "foo"
  t.keys "RET"
  t.type "bar"
  change_view "{ 0 }"
  t.lua [[ned.buffer.get("scratch"):insert(0, "foo ")]]
  t.keys "RET"
  t.settle()
  if command == "replace.query_regexp" then
    t.keys "!"
    t.settle()
  end
  t.expect_text("scratch", "foo foo bar foo")
end

set_text "foo foo"
t.lua "original:set_selections({ 4 })"
t.keys "M-%"
t.type "foo"
t.keys "RET"
t.type "bar"
change_view "{ 0 }"
t.lua [[local b = ned.buffer.get("scratch"); b:insert(b:len(), " foo")]]
t.keys "RET !"
t.settle()
t.expect_text("scratch", "foo bar foo")

-- The replacement must use the search rules from its preview, even after a reload.
set_text "a (a)"
t.keys "M-x replace.regexp RET"
t.type "(a)"
t.keys "RET b"
t.lua [[ ned.opt.regex.syntax = "emacs" ]]
t.keys "RET"
t.settle()
t.expect_text("scratch", "b (b)")
t.lua [[ ned.opt.regex.syntax = "python" ]]

set_text "foo FOO"
t.keys "M-% f o o RET b a r"
t.lua [[ ned.opt.search.case_fold = false ]]
t.keys "RET !"
t.settle()
t.expect_text("scratch", "bar BAR")
t.lua [[ ned.opt.search.case_fold = true ]]

-- A rejected template must not overwrite the previous usable default.
set_text "foo"
ask("C-M-%", "foo", [[\g<2>]])
t.expect_echo_match "invalid group reference"
t.keys "C-M-%"
t.ok(t.screen():find("default foo → bar", 1, true), t.screen())
t.keys "RET !"
t.settle()
t.expect_text("scratch", "bar")

t.file("fresh.txt", "foo foo\n")
for _, key in ipairs { "M-%", "C-M-%" } do
  t.open "fresh.txt"
  t.lua "ned.view.current():set_selections({ 0 })"
  ask(key, "foo", "bar")
  t.ok(t.screen():find("Query replacing", 1, true), t.screen())
  t.keys "q"
  t.settle()
end
t.lua "ned.view.current():set_selections({ 0 })"
t.lua [[ned.spawn(function() ned.command.run "replace.regexp" end)]]
t.settle()
t.type "foo"
t.keys "RET"
t.type "bar"
t.keys "RET"
t.settle()
t.expect_text("fresh.txt", "bar bar\n")
