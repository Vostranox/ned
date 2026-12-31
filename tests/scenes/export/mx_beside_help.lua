-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- size: 100x30

-- Exported command rows show their documentation alongside the selected help page.

local t = ned.test
t.scheme "ned-adv360"
t.open(t.file("notes.txt", "notes\n"))
-- From a buffer in `/`, so the header reads the same on every machine.
t.lua [[ ned.view.current():set_buffer(ned.buffer.create { name = "in-root", dir = "/" }) ]]
t.keys "M-x"
t.settle()
t.type "window.split"
t.settle()
t.keys "M-a"
t.settle()
t.keys ","
t.settle()
