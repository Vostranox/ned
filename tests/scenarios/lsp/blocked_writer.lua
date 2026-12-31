-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- ext: proc
-- Edits still redraw when the language server stops reading its input.
local t = ned.test
local server = dofile(t.root() .. "/tests/support/lsp.lua")
t.open(t.file("other.rs", "fn main() {}\n" .. ("// big document\n"):rep(300000)))
t.settle()
server.start({"--stop-reading-after", "0",
  "--capability", 'textDocumentSync={"openClose":true,"change":2,"save":{"includeText":true}}'})
t.ext("lsp", "fill_writer")
server.wait(function() return t.ext("lsp", "writer_full") end, "job input queue full")
t.record_screens()
server.edit()
t.keys "C-/"
t.advance(20)
-- The manual clock stands still inside t.type, so give each word its own frame.
for _ = 1, 12 do
  for _ = 1, 8 do
    local before = t.publishes()
    t.type "changed "
    t.advance(16)
    t.ok(t.publishes() > before, "redraw during the edit burst")
  end
  t.advance(501)
end
t.eq(t.lua "return ned.buffer.current():text(0, 768)", ("changed "):rep(96))
t.ok(t.screen():find("changed", 1, true), "edit burst redrawn")
server.check()
t.lua "ned.lsp.enable(false)"
