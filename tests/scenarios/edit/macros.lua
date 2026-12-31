-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: clip

-- Macro replay waits for asynchronous commands and stops on failure or interruption.

local t = ned.test
t.area_keys()
t.config [[
  ned.modal.initial_state { plain = "modeless", text = "modeless" }
  ned.keymap.set("global", "C-x C-z", "modal.normal_once")
  ned.keymap.set_many("normal", {
    h = "move.left", i = "move.right", a = "move.down", c = "move.word_forward",
    t = "modal.insert", x = "edit.kill_whole_line",
    u = "clipboard.paste", ["8"] = "cursors.mark_next", ["+"] = "move.buffer_start",
    ["ESC"] = "keyboard.quit_dwim",
  })
]]

local function state()
  return t.ext("clip", "state")
end

local function normal(text)
  t.lua [[ local b = ned.buffer.current(); b:delete(0, b:len()) ]]
  t.lua [[ ned.modal.enter("modeless") ]]
  t.type(text)
  t.lua [[ ned.modal.enter("normal") ]]
  t.keys "+"
end

normal "old\nalpha\nbeta\n"
t.keys "<f3> x <f4>"
t.eq(t.lua "return ned.macro.last()", "x")
t.keys "t <f3> x ESC <f4>"
t.eq(t.lua "return ned.macro.last()", "<state:insert> x ESC")
t.eq(state().text, "xalpha\nbeta\n")
t.keys "<f4>"
t.expect_echo "Keyboard macro stopped. This input requires insert state."
t.eq(state().text, "xalpha\nbeta\n")
t.lua [[ ned.macro.define("typed", ned.macro.last(), { key = "<f10>" }) ]]
t.keys "<f10>"
t.eq(state().text, "xalpha\nbeta\n", "a named copy retains the insert requirement")
t.keys "t C-u 2 C-x e"
t.expect_echo "Keyboard macro stopped. This input requires insert state."
t.eq(state().text, "xxalpha\nbeta\n", "explicit replay in insert state still works")
t.eq(t.lua "return ned.modal.current()", "normal")

normal "a b c d e f g h"
t.keys "<f3>"
t.expect_echo "Defining kbd macro..."
t.keys "c c <f4>"
t.expect_echo "Keyboard macro defined"
t.eq(state().head, 3)
t.keys "<f4>"
t.eq(state().head, 7, "the replay moved two more words")
t.keys "C-u 2 <f4>"
t.eq(state().head, 15, "a count of 2 replays it twice")

normal "ab"
t.lua [[ ned.kill.new("X") ]]
t.keys "<f3> u i <f4>"
t.eq(state().text, "Xab")
t.ext("clip", "slow", 30)
t.keys "<f4>"
t.ext("clip", "wait")
t.eq(state().text, "XaXb", "the yank ran before the motion")
t.eq(state().head, 4)
t.ext("clip", "slow", 0)

normal "abc\nabc"
t.keys "<f3> i <f4>"
t.keys "+ 8"
t.eq(state().count, 2)
t.keys "<f4>"
local heads = {}
for _, s in ipairs(t.lua "return ned.view.current():selections()") do
  heads[#heads + 1] = tostring(s.head)
end
t.eq(table.concat(heads, " "), "1 5", "each cursor moved once")
t.keys "ESC ESC"

normal ""
t.lua [[ ned.modal.enter("modeless") ]]
t.keys "<f3> <f3> SPC <f4>"
t.eq(state().text, "0 ")
t.keys "<f4> <f4>"
t.eq(state().text, "0 1 2 ")

t.keys "C-x e"
t.keys "e"
t.eq(state().text, "0 1 2 3 4 ")

t.keys "<f3> x C-g"
t.keys "<f4>"
t.eq(state().text, "0 1 2 3 4 x5 ", "cancelling preserves the macro and its counter")

t.file("f", "hello\n")
t.keys "<f3> C-x C-f"
t.type "f"
t.keys "RET"
t.type "x"
t.keys "<f4>"
t.expect_text("f", "xhello\n")
t.keys "C-x <left>"
t.keys "<f4>"
t.expect_text("f", "xxhello\n")

t.keys "C-x h C-w"
t.lua [[ ned.modal.enter("modeless") ]]
t.type "a\nb\nc"
t.keys "M-<"
t.keys "<f3> C-e C-f"
t.type "y"
t.keys "<f4>"
t.eq(state().text, "a\nyb\nc", "the definition")
t.keys "C-u 0 <f4>"
t.eq(state().text, "a\nyb\nyc", "the round whose C-f fails at the end types no `y`")
t.eq(state().head, 7, "point stopped where C-f failed")
t.keys "C-f"
t.expect_echo "End of buffer"

t.keys "C-x h C-w <f3>"
t.type "x"
t.keys "<f4> C-x h C-w"
t.keys "C-u 0 <f4> C-g"
t.eq(state().text, "", "the typed C-g stopped the replay before its first round ran")
t.keys "C-u 5 <f4> C-g"
t.eq(state().text, "", "a counted call too")
t.lua [[ ned.opt.keys.interrupt_keys = { "<f7>", "z" } ]]
t.keys "C-u 5 <f4> z"
t.eq(state().text, "", "a printable interrupt key stops replay without inserting")
t.keys "C-u 2 <f4> C-g"
t.eq(state().text, "xx", "a quit binding outside the interrupt list waits its turn")
t.lua [[ ned.option.reset("keys.interrupt_keys") ]]

t.keys "C-x h C-w <f3>"
t.type "a"
t.keys "C-u 3 C-x )"
t.eq(state().text, "aaa")
t.keys "<f3> C-u 3 C-x )"
t.eq(state().text, "aaa", "ending an empty recording never repeats the previous one")
t.type "b"
t.eq(state().text, "aaab", "no prefix is left pending")
t.keys "<f4>"
t.eq(state().text, "aaaba", "the macro is `a` alone")

t.keys "C-x h C-w"
t.type "aa bb cc dd ee ff gg hh"
t.keys "M-< <f3> M-f <f4> M-<"
t.keys "C-u 3 <f4> M-f"
t.eq(state().head, 11, "four words, not two")

t.keys "C-x h C-w"
t.keys "C-u 5 <f3> <f3> SPC <f4>"
t.eq(state().text, "5 ")
t.keys "C-u <f3>"
t.eq(state().text, "5 6 ", "the macro ran once before the definition goes on")
t.type "x"
t.keys "<f4>"
t.keys "<f4>"
t.eq(state().text, "5 6 x7 x", "the appended macro")
t.keys "C-u <f4>"
t.eq(state().text, "5 6 x7 x", "the ring's second macro is a motion")
t.keys "C-x C-k C-p"
t.expect_echo "Macro: M-f"
t.keys "C-x C-k C-n"
t.expect_echo "Macro: <f3> SPC x"

t.keys "C-x h C-w <f3>"
t.type "qér"
t.keys "<f4>"
t.keys "<f4> C-u 2 <f4>"
t.eq(state().text, "qérqérqérqér", "the text replayed with the keys around it")

for _, stop in ipairs { "<f4>", "S-<f4>", "C-u 2 C-x )", "C-x e" } do
  normal ""
  t.keys("<f3> t x " .. stop)
  t.expect_echo "Can only end or call kmacro in NORMAL or SPECIAL state."
  t.keys "ESC <f4>"
  t.expect_echo "Keyboard macro defined"
  t.eq(t.lua "return ned.macro.last()", "t x ESC")
  t.keys "<f4>"
  t.eq(state().text, "xx")
  t.eq(t.lua "return ned.modal.current()", "normal")
end

normal "alpha\nbeta\n"
t.keys "<f3> t C-x C-z <f4> x ESC <f4>"
t.eq(t.lua "return ned.macro.last()", "t x ESC")
t.eq(state().text, "xalpha\nbeta\n")
t.keys "<f4>"
t.eq(state().text, "xxalpha\nbeta\n")
t.eq(t.lua "return ned.modal.current()", "normal")

t.lua [[ ned.modal.enter("modeless") ]]
t.lua [[ ned.macro.define("resume", "C-a C-g x", {key="<f8>"}) ]]
local old = state().text
t.keys "C-a <f8>"
t.settle()
t.eq(state().text, "x"..old, "a quit in the replay does not end it")

normal "\nTwoWords"
t.lua [[
  ned.keymap.set("normal", "s", "case.snake_case")
  ned.macro.define("snake", "s a s", {key="<f9>"})
]]
t.keys "s"
t.expect_echo "No symbol at point"
t.keys "<f9>"
t.eq(state().text, "\ntwo_words", "a blank line leaves the rest of the macro to run")
