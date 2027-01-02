-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox

-- Inflection commands cycle through the configured forms at each cursor within symbol boundaries.

local t = ned.test
t.scheme "ned-adv360"

local function set_text(text)
  t.lua(([[
    local b = ned.window.current().buffer
    b:delete(0, b:len())
    b:insert(0, %q)
    ned.window.current():set_selections({ 0 })
  ]]):format(text))
end

local function run(command)
  t.keys "M-x"
  t.type(command)
  t.keys "RET"
end

set_text("x = ThisIsAFunc;\n")
t.lua "ned.window.current():set_selections({ 6 })"
t.keys "C-M-i"
t.expect_text("scratch", "x = this_is_a_func;\n")
t.keys "C-M-i"
t.expect_text("scratch", "x = ThisIsAFunc;\n")

for i, want in ipairs {
  "thisIsAFunc",
  "this-is-a-func",
  "This_Is_A_Func",
  "this_is_a_func",
  "THIS_IS_A_FUNC",
  "ThisIsAFunc",
} do
  run("case.inflection_all_cycle")
  t.expect_text("scratch", "x = " .. want .. ";\n")
end

t.lua [[
  ned.option.set("case.inflection_forms", { "snake", "upper_snake", "pascal" }, { buffer = ned.buffer.current() })
]]
for _, want in ipairs { "this_is_a_func", "THIS_IS_A_FUNC", "ThisIsAFunc" } do
  run "case.inflection_all_cycle"
  t.expect_text("scratch", "x = " .. want .. ";\n")
end
set_text("foo_bar bazQux\n")
t.lua "ned.window.current():set_selections({ 0, 8 })"
run "case.inflection_all_cycle"
t.expect_text("scratch", "FOO_BAR baz_qux\n")
t.keys "C-M-i"
t.expect_text("scratch", "foo_bar BazQux\n")
t.keys "C-g C-g"

-- Points in one symbol should still agree after it shrinks or grows.
set_text("foo_bar bazQux\n")
t.lua "ned.window.current():set_selections({ 0, 3, 7, 10, 14 })"
for _, step in ipairs { { "FooBar baz_qux\n", 6 }, { "foo_bar BazQux\n", 7 } } do
  t.keys "C-M-i"
  t.expect_text("scratch", step[1])
  local sels = t.lua "return ned.window.current():selections()"
  t.eq(#sels, 2)
  t.eq(sels[1].head, step[2])
  t.eq(sels[2].head, 14)
end
t.keys "C-g C-g"

set_text("x = ThisIsAFunc;\n")
t.lua "ned.window.current():set_selections({ 6 })"
for _, step in ipairs {
  { "case.kebab_case", "this-is-a-func" },
  { "case.capital_snake_case", "This_Is_A_Func" },
  { "case.camel_case", "thisIsAFunc" },
  { "case.upper_snake_case", "THIS_IS_A_FUNC" },
  { "case.pascal_case", "ThisIsAFunc" },
  { "case.snake_case", "this_is_a_func" },
  { "case.camel_case", "thisIsAFunc" },
} do
  run(step[1])
  t.expect_text("scratch", "x = " .. step[2] .. ";\n")
end

local set = t.lua [[ return (pcall(ned.option.set, "case.inflection_forms", { "lisp" })) ]]
t.eq(set, false, "an unknown form")
t.lua [[ ned.option.set("case.inflection_forms", {}, { buffer = ned.buffer.current() }) ]]
run "case.inflection_all_cycle"
t.expect_echo "case.inflection_forms names no form"
t.expect_text("scratch", "x = thisIsAFunc;\n")

-- In Rust a hyphen ends the symbol, even in a subtraction.
t.open(t.file("main.rs", "let v = a[i-1] + foo_bar;\n"))
t.lua "ned.window.current():set_selections({ 10 })"
t.keys "C-M-i"
t.expect_text("main.rs", "let v = a[I-1] + foo_bar;\n")
t.lua "ned.window.current():set_selections({ 20 })"
for _, want in ipairs { "FOO_BAR", "FooBar", "fooBar", "Foo_Bar", "foo_bar" } do
  run "case.inflection_all_cycle"
  t.expect_text("main.rs", "let v = a[I-1] + " .. want .. ";\n")
end

-- Overlapping word counts use the original targets. Each point follows
-- the end of its own range, including an endpoint inside a longer edit.
for i, case in ipairs {
  { "keep abc", "7,8", "upcase_word", -1, "keep ABC", {7,8} },
  { "keep abc", "5,6", "upcase_word", 1, "keep ABC", {8} },
  { "x aBcD y", "2,4", "capitalize_word", 1, "x Abcd y", {6} },
  { "one two three four", "0,4", "upcase_dwim", 2, "ONE TWO THREE four", {7,13} },
  { "STOP ABC DEF GHI", "12,16", "downcase_word", -2, "STOP abc def ghi", {12,16} },
  { "KEEP İAB", "8,9", "downcase_dwim", -1, "KEEP i\u{307}ab", {9,10} },
  -- A blocked cursor must leave the writable part available to other cursors.
  { "abc", "0,1", "upcase_word", 1, "aBC", {0,3}, 0,1 },
  { "abc", "2,3", "upcase_word", -1, "ABc", {2,3}, 2,3 },
  { "Aİ", "0,1", "downcase_word", 1, "Ai\u{307}", {0,4}, 0,1 },
  { "ABC", "0,1", "upcase_word", 1, "ABC", {3}, 0,3 },
  { "AA BB cc", "0,3", "upcase_word", 2, "AA BB CC", {5,8}, 0,1 },
  { "abc def", "0,1,4", "upcase_word", 1, "abc DEF", {0,1,7}, 0,3 },
} do
  local name = ("case-words-%d.txt"):format(i)
  t.open(t.file(name, case[1]))
  if case[7] then
    t.lua(("ned.buffer.current():set_span(%d, %d, {read_only=true})"):format(case[7], case[8]))
  end
  t.lua(([[
    ned.view.current():set_selections({%s})
    ned.spawn(function()
      ned.command.run("case.%s", {}, {prefix = %d})
    end)
  ]]):format(case[2], case[3], case[4]))
  t.settle()
  t.expect_text(name, case[5])
  local sels = t.lua "return ned.view.current():selections()"
  t.eq(#sels, #case[6], case[3])
  for j, head in ipairs(case[6]) do t.eq(sels[j].head, head, case[3]) end
end

-- The second mark lies inside the first word, but the two conversions
-- touch disjoint text. Neither advancing head should swallow the other.
t.open(t.file("word-disjoint.txt", "abc def"))
t.lua [[
  ned.modal.enter("modeless")
  ned.view.current():set_selections({{head=1,mark=0},{head=4,mark=2}}, {region="active"})
]]
run "case.upcase_word"
t.expect_text("word-disjoint.txt", "aBC DEF")
local disjoint = t.lua "return ned.view.current():selections()"
t.eq(#disjoint, 2)
t.eq(disjoint[1].head, 3)
t.eq(disjoint[2].head, 7)
t.type "x"
t.expect_text("word-disjoint.txt", "aBCx DEFx")

-- A refusal at every cursor keeps the original active regions.
t.open(t.file("word-refused.txt", "abc def"))
t.lua [[
  ned.modal.enter("modeless")
  ned.buffer.current():set_span(1, 7, {read_only=true})
  ned.view.current():set_selections({{head=1,mark=0},{head=4,mark=2}}, {region="active"})
]]
run "case.upcase_word"
t.type "x"
t.expect_text("word-refused.txt", "xbc def")

-- Backward word conversion keeps distinct heads even when both marks
-- lie inside the shared replacement and the first character grows.
for _, region in ipairs { "active", "inactive" } do
  local name = "word-marks-" .. region .. ".txt"
  t.open(t.file(name, "İABC"))
  t.lua(([[
    ned.view.current():set_selections({{head=3,mark=2}, {head=5,mark=4}}, {region=%q})
    ned.spawn(function() ned.command.run("case.downcase_word", {}, {prefix=-1}) end)
  ]]):format(region))
  t.settle()
  t.expect_text(name, "i\u{307}abc")
  local sels = t.lua "return ned.view.current():selections()"
  t.eq(#sels, 2)
  t.eq(sels[1].head, 4)
  t.eq(sels[1].mark, 3)
  t.eq(sels[2].head, 6)
  t.eq(sels[2].mark, 5)
end

t.open(t.file("case-mixed.txt", "abc def hij"))
t.lua [[
  ned.view.current():set_selections({{head=0,mark=2},4,{head=11,mark=9}}, {region="active"})
]]
run "case.upcase_dwim"
t.expect_text("case-mixed.txt", "ABc DEF hIJ")
local mixed = t.lua "return ned.view.current():selections()"
t.eq(mixed[1].head, 0)
t.eq(mixed[1].mark, 2)
t.eq(mixed[2].head, 7)
t.eq(mixed[3].head, 11)
t.eq(mixed[3].mark, 9)
run "undo.undo"
t.expect_text("case-mixed.txt", "abc def hij", "one undo covers the regions and the word")
