-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: api

-- A command can move the inactive window without taking either window's jump history.
local t = ned.test
t.scheme "emacs"
local ok, err = t.config(t.guide_snippet("symbols", "Choose what counts as a jump"))
t.ok(ok, err)
t.open(t.file("todo.txt", "one TODO\n"))
t.keys "C-x 2 C-x o"
t.open(t.file("notes.txt", "another file\n"))
t.keys "M-x jump.clear RET M-x move.buffer_end RET M-x jump.back RET"
t.keys "C-x o M-x jump.clear RET"
local target = t.lua "return ned.view.current().id"
t.keys "C-x o"
t.api.start()
local client = t.api.client()
t.api.call(client, "command.run", { name = "user.first_todo", context = { view = target } })
t.api.close(client)
t.eq(t.lua("return ned.buffer.current().name"), "notes.txt")
t.keys "M-x jump.forward RET"
t.eq(t.lua("return ned.view.current():selections()[1].head"), 13, "Forward survived in the focused window")
t.keys "C-x o"
t.eq(t.lua("return ned.view.current():selections()[1].head"), 4, "the requested window moved")
t.keys "M-x jump.back RET"
t.expect_echo "No earlier jump"
