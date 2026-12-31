-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- size: 64x16

-- Incremental search keeps the input on the left and the search tag and count on the right.

local t = ned.test
t.scheme "ned-adv360"
t.file(".project", "")
t.open(t.file("notes.txt", "hello there\nsay hello\nhello again\n"))
t.keys "C-s"
t.type "hello"
t.advance(300)
t.settle()
