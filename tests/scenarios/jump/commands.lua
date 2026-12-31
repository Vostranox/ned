-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- The guide's commands and a Lua command that waits for input share one history.
local t = ned.test
t.scheme "emacs"
t.file("notes.txt", "alpha\nTODO work\n")
t.open "notes.txt"
local ok, err = t.config(t.guide_snippet("symbols", "Choose what counts as a jump") .. [[
  ned.opt.append("jump.commands", "test.place")
  local function choose(cx)
    local choice = ned.prompt.char("Move: ")
    if choice == "n" then return end
    if choice == "e" then cx.buffer:insert(0, "!") end
    cx.view:set_selections({ choice == "f" and 3 or 10 })
    if choice == "f" then ned.user_error("Failed") end
  end
  ned.command.define("test.place", { doc = "Choose a move.", run = choose })
  ned.command.define("test.manual", {
    doc = "Choose a move after a manual push.",
    run = function(cx) ned.jump.push(); choose(cx) end,
  })
  ned.keymap.set("global", "<f5>", "test.place")
  ned.keymap.set("global", "<f6>", "test.manual")
]])
t.ok(ok, err)

local function point()
  return t.lua "return ned.view.current():selections()[1].head"
end

t.keys "C-f M-x move.line_end RET"
t.eq(point(), 5)
t.keys "M-x jump.back RET"
t.eq(point(), 1, "move.line_end was added in init.lua")
t.keys "<f5> y"
t.eq(point(), 10)
t.keys "M-x jump.back RET"
t.eq(point(), 1, "the Lua command waited for input")
t.keys "<f5> n"
t.eq(point(), 1)
t.keys "<f5> C-g"
t.expect_echo "Cancelled"
t.keys "<f5> f"
t.expect_echo "Failed"
t.eq(point(), 3, "the command moved before failing")
t.keys "M-x jump.forward RET"
t.eq(point(), 10, "no move, cancellation and failure all kept the forward jump")
t.keys "M-x jump.back RET"
t.eq(point(), 3)
t.keys "<f5> e"
t.eq(point(), 10)
t.keys "M-x jump.back RET"
t.eq(point(), 4, "the starting place followed the insertion")
t.keys "M-x jump.forward RET"
t.eq(point(), 10)

t.keys "M-x user.first_todo RET"
t.eq(point(), 7)
t.keys "M-x jump.back RET"
t.eq(point(), 10, "jump.back follows a manual Lua push")
t.keys "M-x jump.forward RET"
t.eq(point(), 7)
t.lua "ned.jump.back()"
t.eq(point(), 10)
t.keys "<f6> n <f6> C-g"
t.expect_echo "Cancelled"
t.keys "<f6> f"
t.expect_echo "Failed"
t.eq(point(), 3)
t.keys "M-x jump.forward RET"
t.eq(point(), 7, "an unsuccessful manual jump also preserves Forward")
t.lua [[
  ned.jump.push()
  ned.view.current():set_selections({0})
  ned.jump.back()
]]
t.eq(point(), 7, "a standalone push records immediately")
