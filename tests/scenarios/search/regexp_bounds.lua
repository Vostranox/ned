-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Regular expression lookaround can inspect text beyond the search bounds.

local t = ned.test
t.area_keys()
t.config [[ ned.opt.regex.syntax = "python" ]]

local function point()
  return t.lua "return ned.view.current():selections()[1].head"
end

t.lua [[
  ned.buffer.current():insert(0, "a" .. string.rep(" ", 4095) .. "é\nAé")
  ned.view.current():set_selections({1})
]]
for _, pattern in ipairs { [[a(?= )]], [[a(?=\s)]] } do
  t.keys "C-u C-r"
  t.type(pattern)
  t.settle()
  t.eq(point(), 0, "backward lookahead into a long line")
  t.keys "C-g"
  t.eq(point(), 1, "cancel returns to the start")
end

t.keys "C-u C-s"
t.type [[\u41]]
t.expect_echo_match "incomplete input"
t.keys "C-g C-g"
t.keys "C-u C-s"
t.type [[(?a:\w)\w]]
t.settle()
t.eq(point(), #t.buffer("scratch"), "the second word character can be accented")
t.keys "RET"

-- Keep the answer while a moved lookbehind on a long line is checked on the pool.
for _, preceding in ipairs { "a", "z" } do
  t.lua [[
    local b = ned.buffer.get("scratch")
    b:delete(0, b:len())
    b:insert(0, "ab" .. string.rep("x", 20000))
    ned.window.current():set_selections({0})
  ]]
  t.keys "C-M-%"
  t.type [[(?<=a)b]]
  t.keys "RET q RET"
  t.settle()
  t.ok(t.screen():find("Query replacing", 1, true), t.screen())
  t.lua(([[ned.buffer.get("scratch"):insert(1, %q)]]):format(preceding))
  t.keys "y"
  t.settle()
  t.eq(t.buffer("scratch"):sub(1, 3), preceding == "a" and "aaq" or "azb")
  t.ok(not t.screen():find("Query replacing", 1, true), t.screen())
end

-- The second a is outside the region, but prevents the first branch's end assertion.
t.lua [[
  local b = ned.buffer.current()
  b:delete(0, b:len())
  b:insert(0, "aa")
  ned.window.current():set_selections({{mark=0, head=1}}, {region="active"})
]]
t.keys "C-M-%"
t.type [[(a$)|(a+)]]
t.keys "RET"
t.type [[<\g<2>>]]
t.keys "RET"
t.settle()
t.ok(t.screen():find("with <a>", 1, true), t.screen())
t.keys "!"
t.settle()
t.expect_text("scratch", "<a>a")

t.lua "ned.opt.regex.syntax = 'emacs'"
t.keys "C-u C-r"
t.type [[\(?18446744073709551615:a\)\(b\)]]
t.expect_echo_match "incomplete input"
t.keys "C-g"
