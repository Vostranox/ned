-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

local t = ned.test
t.scheme "emacs"
local main = t.file("rust/main.rs", "fn main() { parser(); }\n")
t.file("rust/.project", "")
t.file("rust/src/parser.rs", "pub fn parser() {}\n")
t.keys "<f1> x file.find RET"
t.open(main)
t.lua [[ ned.spawn(function() ned.index.files { paths = { "src/parser.rs" } } end) ]]
t.settle()
for _, answer in ipairs { "C-g", "RET" } do
  t.keys "M-g I"
  t.type "parser"
  t.advance(200)
  t.settle()
  t.keys(answer)
  t.settle()
  t.eq(t.lua "return ned.buffer.current().name", answer == "RET" and "parser.rs" or "main.rs")
end
