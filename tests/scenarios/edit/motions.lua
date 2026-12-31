-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: clip

-- Normal-state motions honor counts, goal columns and prompt boundaries.

local t = ned.test
t.area_keys()
t.config [[
  ned.keymap.set_many("normal", {
    h = "move.left", i = "move.right", a = "move.down", e = "move.up",
    c = "move.word_forward", d = "move.word_backward", f = "move.indentation",
    j = "move.visual_line_start", o = "move.visual_line_end",
    [","] = "move.paragraph_forward", ["."] = "move.paragraph_backward",
    ["+"] = "move.buffer_start", ["-"] = "move.buffer_end",
  })
]]

local function state()
  return t.ext("clip", "state")
end

-- Typing a newline would inherit the previous line's indentation.
t.lua [[ ned.buffer.current():insert("foo-bar baz\n    indented line\nshort\n\npara two\nend") ]]
t.lua [[ ned.modal.enter("normal") ]]
t.eq(t.lua "return ned.modal.current()", "normal")

t.keys "+"
t.eq(state().head, 0)
t.expect_echo "Mark set"

t.keys "c"
t.eq(state().head, 3, "`c` stops after `foo`")
t.keys "c"
t.eq(state().head, 7, "then after `bar`")
t.keys "C-u 2 c"
t.eq(state().head, 24, "a count of 2 crosses the line break")
t.keys "d"
t.eq(state().head, 16, "`d` goes to the start of the word")

t.keys "+ i i"
t.eq(state().head, 2)
t.keys "C-u 3 h"
t.eq(state().head, 0, "three back stops at the start")
t.expect_echo "Beginning of buffer"
t.keys "h"
t.expect_echo "Beginning of buffer"
t.eq(state().head, 0)

t.keys "a f"
t.eq(state().head, 16, "the first character after the blanks")
t.keys "a"
t.eq(state().head, 34, "column 4 of the next line")
t.keys "e"
t.eq(state().head, 16, "the goal column comes back")

t.keys "o"
t.eq(state().head, 29)
t.keys "j"
t.eq(state().head, 12)

t.keys "+ ,"
t.eq(state().head, 36, "the blank line after the first paragraph")
t.keys ","
t.eq(state().head, 49, "the end of the last paragraph")
t.keys "."
t.eq(state().head, 36, "back to the blank line before the second paragraph")

t.keys "-"
t.eq(state().head, 49)
t.keys "+ C-u 5 -"
t.eq(state().head, 30, "half way back, then the next line start")

t.keys "- h h C-u 5 i"
t.eq(state().head, 49, "at the end")
t.expect_echo "End of buffer"

t.lua [[ ned.view.current():set_selections({ 0, 4, 37, 40 }) ]]
t.keys ","
local heads = {}
for _, s in ipairs(t.lua "return ned.view.current():selections()") do
  heads[#heads + 1] = tostring(s.head)
end
t.eq(table.concat(heads, " "), "36 49", "the cursors merged at the two paragraph ends")
t.lua [[ ned.view.current():set_selections({ 49 }) ]]

t.lua [[ ned.modal.enter("modeless") ]]
t.keys "M-< C-u C-u C-u C-u C-u C-u C-u C-u C-u C-u C-u C-u C-u C-u C-u C-u C-u C-u C-u C-u C-u C-u C-u C-u C-u C-u C-u C-u C-u C-u C-u C-u C-u C-a"
t.eq(state().head, 46, "the start of the last line")
t.eq(t.echo(), nil, "no internal error")

t.keys "M-x"
t.type "abc"
t.keys "C-x h"
local prompt = state()
t.eq(prompt.text, "Run command: abc")
t.eq(string.format("%d %s", prompt.head, tostring(prompt.mark)), "13 16", "the region is the input")
t.keys "C-g"
