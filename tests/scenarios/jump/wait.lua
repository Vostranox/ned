-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Typing after the input gate opens belongs to the user, even if the command later succeeds.
local t = ned.test
t.scheme "emacs"
t.open(t.file("notes.txt", "alpha\nbeta\n"))
t.lua [[
  ned.opt.append("jump.commands", "test.wait")
  ned.command.define("test.wait", {
    doc = "Wait between optional moves.",
    run = function(cx)
      if before then cx.view:set_selections({ before }) end
      ned.sleep(1000)
      if after then cx.view:set_selections({ after }) end
      finished = true
    end,
  })
  ned.keymap.set("global", "<f5>", "test.wait")
]]

local function point()
  return t.lua "return ned.view.current():selections()[1].head"
end

local function wait(key)
  t.lua "finished = false"
  t.keys "<f5>"
  t.advance(250)
  t.keys(key)
  t.eq(t.lua "return finished", false)
  t.advance(750)
  t.eq(t.lua "return finished", true)
end

t.keys "M-x jump.clear RET M-x move.buffer_end RET M-x jump.back RET"
t.eq(point(), 0)
wait("x")
t.eq(point(), 1)
t.keys "M-x jump.forward RET"
t.eq(point(), 12, "typing shifted the saved end and the sleeping command kept it")
t.keys "M-x jump.clear RET"
t.lua "after = 4"
wait("C-b")
t.eq(point(), 4)
t.keys "M-x jump.back RET"
t.eq(point(), 12, "a real move after intervening input keeps its original departure")
t.lua "before, after = 3, nil"
wait("C-f")
t.eq(point(), 4)
t.keys "M-x jump.back RET"
t.eq(point(), 12, "a move before the wait also counts")
