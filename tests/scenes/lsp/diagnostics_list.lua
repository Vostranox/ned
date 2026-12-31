-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- size: 106x20
-- scale: 2
-- The diagnostics list shows severity and source locations at double scale.

local t = ned.test
t.scheme "ned-adv360"
t.config [[ ned.popup.match { mode = "diagnostic-list", action = "right", select = true } ]]
t.file("app/.project", "")
t.open(t.file("app/src/parse.rs", "pub fn parse(input: &str) -> usize {\n    input.len()\n}\n"))
t.lua [[
  ned.opt.lsp.diagnostics = true
  ned.lsp.diagnostics.set(ned.buffer.current(), "clippy", {
    { start = { line = 1, col = 7 }, severity = "hint", message = "Consider adding a usage example" },
    { start = { line = 2, col = 4 }, severity = "info", message = "This expression returns a byte count" },
  })
]]
t.open(t.file("app/src/main.rs", "fn main() {\n    let value = parse(input);\n}\n"))
t.lua [[
  ned.lsp.diagnostics.set(ned.buffer.current(), "rustc", {
    { start = { line = 2, col = 8 }, severity = "warning", code = "unused_variables",
      message = "Unused variable `value`" },
    { start = { line = 2, col = 22 }, severity = "error", code = "E0425",
      message = "Cannot find value `input` in this scope. Pass the input string to the parser." },
  })
]]
t.keys "M-g d l"
t.settle()
