-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Yes-or-no prompts accept single keys and reappear after an invalid answer.

local t = ned.test
t.area_keys()
t.config [[
  ned.command.define("test.ask", {
    doc = "Ask a question and insert the answer.",
    run = function(cx) cx.buffer:insert(ned.prompt.yes_no("Insert? ") and "yes" or "no") end,
  })
  ned.keymap.set("global", "<f5>", "test.ask")
]]
t.keys "<f5>"
t.ok(t.screen():find("Insert? (y or n)", 1, true), "the question and its answers")
t.keys "x"
t.expect_echo "Please answer y or n."
t.expect_text("scratch", "")
t.advance(2000)
t.expect_echo(nil)
t.ok(t.screen():find("Insert? (y or n)", 1, true), "the prompt is back after the timeout")
t.keys "y"
t.expect_text("scratch", "yes")
t.keys "<f5> n"
t.expect_text("scratch", "yesno")
t.keys "<f5> C-g"
t.expect_echo "Cancelled"
t.expect_text("scratch", "yesno")

t.keys "<f5> ,"
t.keys "<f5> ."
t.keys "<f5> !"
t.keys "<f5> <delete>"
t.expect_text("scratch", "yesnoyesyesyesno")
t.keys "<f5> C-]"
t.expect_echo "Cancelled"
t.keys "<f5> ESC"
t.expect_echo "Cancelled"
t.expect_text("scratch", "yesnoyesyesyesno")

for _, send in ipairs({"message", "notify"}) do
  t.keys "<f5>"
  t.lua('ned.' .. send .. '("File indexed")')
  t.ok(t.screen():find("Insert? (y or n)", 1, true), "late " .. send .. " leaves the question visible")
  t.keys "n"
  t.expect_echo "File indexed"
end
