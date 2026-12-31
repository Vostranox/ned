-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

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
