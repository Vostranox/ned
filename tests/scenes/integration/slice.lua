-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- size: 80x24

-- A saved Rust edit appears with syntax highlighting and the cursor at the start of the line.

local t = ned.test
t.area_keys()
-- Hide the fixture directory because its process ID changes on every run.
t.lua [[ ned.opt.modeline.path = "name" ]]
t.file("hello.rs", 'fn main() {\n    let greeting = "hello";\n    println!("{greeting}, world");\n}\n')
t.open "hello.rs"
t.keys "C-n C-e"
t.type " // edited in ned"
t.keys "C-x C-s"
t.expect_echo_match "^Wrote "
t.keys "C-a"
t.expect_text(
  "hello.rs",
  'fn main() {\n    let greeting = "hello"; // edited in ned\n    println!("{greeting}, world");\n}\n'
)
