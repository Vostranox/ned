-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Window cycling visits the prompt last, following tests/data/oracles/keymap/prompt-cd.txt.

local t = ned.test
t.area_keys()
t.config [[
  ned.command.define("test.ask", {
    doc = "Ask for a name and insert it.",
    run = function(cx) cx.buffer:insert("<" .. ned.prompt.text("Name: ") .. ">") end,
  })
  ned.keymap.set("global", "<f5>", "test.ask")
  ned.keymap.set("prompt", "C-d", "window.other")
  ned.keymap.set("global", "C-d", "window.other")
]]
t.keys "<f5> a"
t.eq(t.lua "return ned.view.current().role", "prompt")
t.keys "C-d"
t.eq(t.lua "return ned.view.current().role", "window", "focus left the prompt")
t.ok(t.screen():find("\na [^\n]* Name"), "the prompt stays open with its input")
t.keys "x"
t.expect_text("scratch", "x")
t.keys "C-d"
t.eq(t.lua "return ned.view.current().role", "prompt", "with one window the cycle comes back")
t.keys "b RET"
t.expect_text("scratch", "x<ab>")

t.keys "C-x 2 C-x o"
t.lua [[ top, bottom = ned.window.list()[1], ned.window.list()[2] ]]
t.ok(t.lua "return ned.window.current() == bottom", "the prompt is asked from the bottom window")
t.keys "<f5> c C-d"
t.ok(t.lua "return ned.window.current() == top", "from the prompt to the frame's first window")
t.eq(t.lua "return ned.view.current().role", "window")
t.keys "C-d"
t.ok(t.lua "return ned.window.current() == bottom", "then the second window")
t.keys "C-d"
t.eq(t.lua "return ned.view.current().role", "prompt", "and the prompt again")
t.ok(t.screen():find("\nc [^\n]* Name"), "its input kept")
t.eq(t.lua "return #ned.view.list()", 3, "one prompt: the cycle opened no other")
t.keys "C-d C-g"
t.eq(t.lua "return #ned.view.list()", 2, "C-g from a window aborts the prompt")
