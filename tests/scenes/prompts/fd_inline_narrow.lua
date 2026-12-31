-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- size: 64x20

-- The inline file picker fits its label and overflowing results in a narrow frame.

local t = ned.test
t.scheme "ned-adv360"
t.file(".project", "")
for n = 1, 63 do
  t.file(("include/rapid_%02d.h"):format(n), "")
end
t.open(t.file("notes.txt", "notes\n"))
t.lua [[ ned.opt.prompt.layout = "inline" ]]
t.keys "M-s"
t.settle()
t.type "rapid"
t.advance(300)
t.settle()
