-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- The first document must be safe to type in without opening or creating a file.
local t = ned.test
t.scheme "emacs"
t.lua [[
  ned.opt.files.start_untitled = true
  ned.opt.server.persistent = false
  ned.keymap.set("global", "<f5>", "file.new")
  ned.keymap.set("global", "<f6>", "buffer.kill_current")
]]
t.settle()
local function draft()
  t.eq(t.lua [[ return ned.view.current().role ]], "window")
  t.eq(t.lua [[ return ned.buffer.current().name ]], "Untitled")
  t.eq(t.lua [[ return ned.buffer.current().path ]], nil)
  t.eq(t.lua [[ return ned.buffer.current().modified ]], true)
  t.expect_text("Untitled", "x")
  local sels = t.lua [[ return ned.view.current():selections() ]]
  t.eq(#sels, 1)
  t.ok(sels[1].primary and sels[1].head == 1 and not sels[1].mark, "one caret after x")
end

t.keys "x"
draft()
t.lua [[ first_draft = ned.buffer.current() ]]
t.keys "<f5> y"
t.lua [[ second_draft = ned.buffer.current() ]]
t.keys "M-x server.restart RET"
t.settle()
t.expect_messages "Save or close untitled documents before restarting"
t.eq(t.lua [[ return first_draft:text(0, 1) ]], "x")
t.eq(t.lua [[ return second_draft:text(0, 1) ]], "y")
t.ok(t.lua [[ return first_draft.modified and second_draft.modified ]])
t.keys "<f6> y"
draft()
t.keys "C-x C-s"
t.eq(t.lua [[ return ned.view.current().role ]], "prompt")
t.keys "C-g"
draft()
t.keys "<f6>"
t.ok(t.screen():find("Untitled modified", 1, true), t.screen())
t.keys "n"
draft()
t.keys "C-x C-c"
t.ok(t.screen():find("Save file Untitled", 1, true), t.screen())
t.keys "n"
t.ok(t.screen():find("1 unsaved (Untitled)", 1, true), t.screen())
t.keys "n"
draft()
local path = t.file("project/.keep", ""):gsub("%.keep$", "first.txt")
t.keys "C-x C-s"
t.type(path)
t.keys "RET"
t.settle()
local saved = assert(io.open(path, "rb"))
t.eq(saved:read("a"), "x\n")
saved:close()
t.eq(t.lua [[ return ned.buffer.current().path ]], path)
t.eq(t.lua [[ return ned.buffer.current().modified ]], false)
t.keys "<f6>"
t.ok(not t.lua [[ return ned.buffer.get("first.txt") ~= nil ]], "closed the saved document")
