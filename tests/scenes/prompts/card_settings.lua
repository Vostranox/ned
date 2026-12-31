-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- size: 100x30

-- The settings card aligns option values and descriptions without a preview.

local t = ned.test
t.scheme "ned-adv360"
t.file(".project", "")
t.open(t.file("notes.txt", "notes\n"))
t.lua [[ ned.opt.prompt.layout = "float" ]]
t.keys "M-x settings.change RET"
t.advance(300)
t.settle()
t.type "font."
t.advance(300)
t.settle()
