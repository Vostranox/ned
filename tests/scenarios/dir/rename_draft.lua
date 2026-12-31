-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: watch

local t = ned.test
t.scheme "emacs"
local old = t.file("rename/a.txt", "disk\n")
local draft = old:gsub("a%.txt$", "new-a.txt")
t.open(draft)
t.settle()
t.type "draft"
t.open(old)
t.settle()
t.type "edited "
t.keys "C-x C-j"
t.settle()

local function unchanged()
  t.settle()
  t.ok(not io.open(draft, "rb"), "a move must not take the open draft's name")
  t.expect_text("a.txt", "edited disk\n")
  t.expect_text("new-a.txt", "draft")
end

t.keys "R new-a.txt RET"
unchanged()
t.expect_messages "new%-a%.txt is in use by another buffer"
t.keys "M-x act.rename_file RET new-a.txt RET"
unchanged()
t.keys "C-x C-q"
t.type "new-"
t.keys "C-c C-c"
unchanged()
t.expect_messages "a%.txt %-> new%-a%.txt"
