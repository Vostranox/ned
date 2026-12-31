-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- A macro skips password input while recording and pauses at the masked prompt during replay.

local t = ned.test
t.area_keys()
t.config [[
  ned.modal.initial_state { plain = "modeless" }
  ned.command.define("test.secret", {
    doc = "Read a secret and insert its length.",
    run = function(cx)
      local secret = ned.prompt.text { prompt = "Password: ", masked = true }
      cx.buffer:insert("<" .. #secret .. ">")
    end,
  })
  ned.keymap.set("global", "<f8>", "test.secret")
  ned.command.define("test.plain", {
    doc = "Read a text and insert it.",
    run = function(cx) cx.buffer:insert(ned.prompt.text { prompt = "Text: " }) end,
  })
  ned.keymap.set("global", "<f7>", "test.plain")
]]

local config = t.lua "return ned.dirs.config"
local w = t.file("w.txt", "")
t.open(w)
t.lua [[ ned.modal.enter("modeless") ]]

t.keys "<f3> <f8>"
t.settle()
t.type "hunter2"
t.keys "DEL RET"
t.settle()
t.keys "x <f4>"
t.expect_echo "Keyboard macro defined"
t.eq(t.buffer "w.txt", "<6>x", "the recording ran")
t.eq(t.lua "return ned.macro.last()", "<f8> x", "the password's keys are not in the macro")

t.keys "C-x C-k n"
t.type "login"
t.keys "RET"
t.keys "M-x"
t.type "macro.save"
t.keys "RET"
t.settle()
t.open(config .. "/macros.lua")
local saved = t.buffer "macros.lua" or ""
t.ok(saved:find('ned.macro.define("login", "<f8> x")', 1, true), saved)
t.ok(not saved:find("hunte", 1, true) and not saved:find(" h u ", 1, true), saved)
t.open(w)
t.lua [[ ned.window.current():set_selections({ 4 }) ]]

t.keys "<f4>"
t.settle()
t.ok(t.screen():find("Password", 1, true), "the prompt waits: " .. t.screen())
t.eq(t.buffer("Minibuf-1"), "Password: ", "no replayed key typed into it")
t.expect_messages "Keyboard macro stopped: a password prompt takes typed keys only"
t.type "abc"
t.keys "RET"
t.settle()
t.eq(t.buffer "w.txt", "<6>x<3>", "the user's answer, and nothing replayed after it")
local messages = t.buffer "*Messages*" or t.buffer "Messages" or ""
t.ok(not messages:find("hunte", 1, true), messages)

t.keys "<f3> <f7>"
t.settle()
t.type "qz"
t.keys "RET"
t.keys "<f4>"
t.settle()
t.eq(t.lua "return ned.macro.last()", "<f7> q z RET")
t.keys "<f4>"
t.settle()
t.eq(t.buffer "w.txt", "<6>x<3>qzqz", "the replay answered the plain prompt")
