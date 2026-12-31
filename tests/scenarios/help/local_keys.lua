-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

local t = ned.test
t.scheme "ned-adv360"
t.open(t.file("plain.txt", "word\n"))
local function unbound(command)
  return t.lua(([[
    for _, name in ipairs(ned.keys.unbound()) do if name == %q then return true end end
    return false
  ]]):format(command))
end
t.ok(unbound("act.next_symbol"), "point is on an identifier")
t.keys "M-x act.next_symbol"
t.settle()
t.eq(t.lua "return ned.picker.session().current", "act.next_symbol")
t.ok(unbound("act.run"), "a command is selected in the picker")
t.keys "M-x act.run"
t.settle()
t.eq(t.lua "return ned.picker.session().current", "act.run")
t.keys "C-g C-g"
t.keys "M-x keys.unbound RET"
t.settle()
local page = t.buffer "Help"
t.ok(page:find("\n  move.line_start ", 1, true), "a key in another map does not count here")
t.ok(page:find("\n  act.previous_symbol ", 1, true), "Help includes identifier actions")
t.ok(not page:find("\n  markdown.preview ", 1, true), "the command prompt hides Markdown commands here")
t.keys "q"
t.lua "ned.opt.command.show_all = true"
t.ok(unbound("markdown.preview"), "show all includes commands from other modes")
t.keys "M-x markdown.preview"
t.settle()
t.eq(t.lua "return ned.picker.session().current", "markdown.preview")
t.keys "C-g"
t.lua "ned.opt.command.show_all = false"

local function documented(map, command)
  t.lua(("ned.message(%q)"):format("\\<" .. map .. ">\\[" .. command .. "]"))
  return t.echo()
end
t.ok(documented("dir", "dir.details_toggle") ~= "(", "the special state uses that key to scroll")
t.ok(documented("archive", "list.visit") ~= "e", "the special state uses that key to move up")

t.scheme "emacs"
t.keys "<f1> b"
t.settle()
t.keys "SPC SPC"
t.settle()
local down = t.lua "return ned.view.current():visible_range().first_line"
t.keys "S-SPC"
t.settle()
t.ok(t.lua("return ned.view.current():visible_range().first_line") < down, "Shift-Space pages back in Help")
t.keys "q"
t.open(t.file("spaces.txt", ""))
t.keys "S-SPC"
t.eq(t.buffer "spaces.txt", " ", "an unbound Shift-Space inserts a space")
