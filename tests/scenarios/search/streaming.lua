-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- An in-flight search keeps its original result even when an edit adds a new match.

local t = ned.test
t.area_keys()

-- Edit before settling so even a fast background scan is still pending.
t.lua [[
  local b = ned.buffer.create { name = "log", text = ("lines of output\n"):rep(400000) .. "@" }
  ned.window.current():set_buffer(b)
  ned.window.current():set_selections({0})
  ned.on("command.post", function(ev)
    if ev.command == "isearch.printing_char" and output then
      b:insert(1, output)
      output = nil
    end
  end)
]]

t.lua [[ output = "@" ]]
t.keys "C-s @ RET"
t.settle()
t.eq(t.lua "return output", nil)
t.eq(t.lua "return ned.window.current():selections()[1].head",
     t.lua "return ned.buffer.current():len()", "the original match moved with its text")

t.lua [[ ned.window.current():set_selections({0}); output = "!" ]]
t.keys "C-s !"
t.settle()
t.eq(t.lua "return output", nil)
t.eq(t.lua "return ned.window.current():selections()[1].head", 0, "the miss stands")
t.keys "C-g C-g"
