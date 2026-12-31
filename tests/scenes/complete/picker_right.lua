-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- size: 100x30

-- The floating file picker places the preview to the right of the results.

local t = ned.test
t.scheme "ned-adv360"
t.file(".project", "")
t.file("src/main.rs", 'fn main() {\n    println!("hello");\n}\n')
t.file("src/lib.rs", "pub fn helper() -> u32 {\n    42\n}\n")
t.file("README.md", "# demo\n")
t.open(t.file("notes.txt", "notes\n"))
t.lua [[
  ned.opt.prompt.layout = "float"
  ned.opt.picker.preview = "right"
]]
t.keys "M-s"
t.settle()
t.type ".rs"
t.advance(300)
t.settle()
t.keys "C-n"
t.advance(300)
t.settle()
