-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

local t = ned.test
t.scheme "emacs"
t.open(t.file("main.txt", "main"))
t.lua [[ ned.opt.space.buffers = "own"; ned.space.switch("work") ]]
t.open(t.file("clean.txt", "clean"))
t.open(t.file("draft.txt", "notes"))
t.type "new "
t.keys "C-x 3 C-x t 2 C-x t o"
t.keys "M-x space.kill RET RET y C-g"
t.settle()
t.eq(t.lua("return ned.space.current().name"), "work")
t.eq(t.lua("return #ned.tab.list()"), 2)
t.eq(t.lua("return #ned.window.list()"), 2)
t.expect_text("clean.txt", "clean")
t.keys "M-x space.kill RET RET y n"
t.settle()
t.eq(t.lua("return ned.space.current().name"), "main")
t.eq(t.buffer("clean.txt"), nil)
t.expect_text("draft.txt", "new notes")
