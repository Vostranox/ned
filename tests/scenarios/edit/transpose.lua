-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox

-- Transpose checks text and byte positions against tests/data/oracles/transpose/ at each cursor.

local t = ned.test
t.area_keys()
t.config [[
  ned.keymap.set("global", "<f9>", "test.probe")
  ned.command.define("test.probe", {
    doc = "Remember whether the region is active.",
    run = function(cx) probe = cx.region_active end,
  })
]]

local function fresh(text, head, mark, active)
  t.lua(string.format(
    [[ local b = ned.buffer.current(); b:delete(0, b:len()); b:insert(0, %q)
       ned.view.current():set_selections({ { head = %d, mark = %s } }, { region = %q }) ]],
    text, head, tostring(mark), active and "active" or "inactive"))
end

local function region_active()
  t.keys "<f9>"
  return t.lua "return probe"
end

local function at()
  local list = {}
  for _, s in ipairs(t.lua "return ned.view.current():selections()") do
    list[#list + 1] = s.mark and string.format("%d/%d", s.head, s.mark) or tostring(s.head)
  end
  return table.concat(list, " ")
end

fresh("abcd", 2)
t.keys "C-t"
t.expect_text("scratch", "acbd")
t.eq(at(), "3", "after the two")

fresh("abc", 0)
t.keys "C-t"
t.expect_echo "Beginning of buffer"
t.expect_text("scratch", "abc")
fresh("foo bar", 7)
t.keys "M-t"
t.expect_echo "Don’t have two things to transpose"
t.expect_text("scratch", "foo bar")
t.eq(at(), "7", "a failed cursor stays")
fresh("foo bar", 1)
t.keys "C-u 0 M-t"
t.expect_echo "No mark set in this buffer"

fresh("foo, bar", 3)
t.keys "M-t"
t.expect_text("scratch", "bar, foo")
t.eq(at(), "8", "the punctuation stays between them")
fresh("x a bbb c", 3, 0)
t.keys "M-t"
t.expect_text("scratch", "x bbb a c")
t.eq(at(), "7/0", "the mark keeps its place")

fresh("abcd", 2, 0, true)
t.eq(region_active(), true, "the region is active before")
t.keys "C-t"
t.expect_text("scratch", "acbd")
t.eq(at(), "3/0")
t.eq(region_active(), false, "C-t deactivated it")
fresh("one two three four", 1, 9, true)
t.keys "C-u 0 M-t"
t.expect_text("scratch", "three two one four")
t.eq(at(), "13/0")
t.eq(region_active(), false, "C-u 0 M-t deactivated it")

fresh("ab cd", 1)
t.lua [[ ned.view.current():set_selections({ 1, 4 }) ]]
t.keys "C-t"
t.expect_text("scratch", "ba dc")
t.eq(at(), "2 5")
t.keys "C-_"
t.expect_text("scratch", "ab cd")
fresh("one two three four", 1)
t.lua [[ ned.view.current():set_selections({ 1, 13 }) ]]
t.keys "M-t"
t.expect_text("scratch", "two one four three")
t.eq(at(), "7 18")
t.keys "C-_"
t.expect_text("scratch", "one two three four")

-- Only a zero count uses marks as targets. A later mark can lie inside
-- the earlier swap even though the two swaps are disjoint.
t.lua [[ ned.view.current():set_selections({{head=3,mark=0},{head=13,mark=5}}, {region="active"}) ]]
t.keys "M-t"
t.expect_text("scratch", "two one four three")
t.keys "C-_"
t.expect_text("scratch", "one two three four")
t.eq(at(), "3/0 13/5", "undo restores both marks")

fresh("abcdef", 1)
t.lua [[ ned.view.current():set_selections({{head=1,mark=0},{head=4,mark=1}}, {region="active"}) ]]
t.keys "C-t"
t.expect_text("scratch", "bacedf")
t.eq(region_active(), false)
fresh("abcdef", 1)
t.lua [[ ned.view.current():set_selections({{head=1,mark=0},{head=2,mark=1}}, {region="active"}) ]]
t.keys "C-t"
t.expect_text("scratch", "acbdef", "genuinely overlapping swaps still run only once")
fresh("abcdef", 0)
t.lua [[ ned.view.current():set_selections({{head=0,mark=2},{head=3,mark=5}}, {region="active"}) ]]
t.keys "C-u 0 C-t"
t.expect_text("scratch", "cbafed")
t.eq(at(), "2/0 5/3", "zero swaps each head with its own mark")

-- A backward swap can move the earlier cursor onto a different pair.
fresh("abcdef", 4)
t.lua [[ ned.view.current():set_selections({ 4, 5 }) ]]
t.keys "M-- C-t"
t.expect_text("scratch", "abcedf", "the overlapping cursor leaves b and c alone")
t.eq(at(), "3 4")
t.keys "C-_"
t.expect_text("scratch", "abcdef")
t.eq(at(), "4 5")

fresh("aa bb cc dd ee", 8)
t.lua [[ ned.view.current():set_selections({ 8, 11 }) ]]
t.keys "M-- M-t"
t.expect_text("scratch", "aa bb dd cc ee", "an overlap cannot swap the preceding words")

-- The later swap moves the newline. The earlier cursor was at line end.
fresh("ab\nc", 2)
t.lua [[ ned.view.current():set_selections({ 2, 3 }) ]]
t.keys "C-t"
t.expect_text("scratch", "bac\n", "touching swaps both use their original targets")
t.eq(at(), "2 4")

fresh("abc", 1)
t.lua [[ ned.buffer.current().read_only = true ]]
t.keys "C-t"
t.expect_echo "scratch is read-only: C-x C-q makes it editable"
t.keys "M-t"
t.expect_echo "scratch is read-only: C-x C-q makes it editable"
t.expect_text("scratch", "abc")
t.lua [[ ned.buffer.current().read_only = false ]]

t.keys "M-x"
t.type "ab"
t.keys "C-t"
t.eq(t.lua "return ned.picker.session().input", "ba", "the input's last two")
t.keys "C-a C-t"
t.expect_echo "Beginning of buffer"
t.eq(t.lua "return ned.picker.session().input", "ba", "the label stays")
t.keys "C-g"

t.open(t.file("guarded.txt", "abcdef"))
t.lua [[
  ned.buffer.current():set_span(3,4,{read_only=true})
  ned.view.current():set_selections({{head=1,mark=0},{head=4,mark=1}}, {region="active"})
]]
t.keys "C-t"
t.expect_text("guarded.txt", "bacdef", "rollback leaves the disjoint swap available")
t.lua [[
  ned.buffer.current():set_span(0,1,{read_only=true})
  ned.view.current():set_selections({{head=1,mark=0},{head=4,mark=1}}, {region="active"})
]]
t.keys "C-t"
t.expect_text("guarded.txt", "bacdef")
t.eq(region_active(), true, "failure at both cursors preserves the region")
