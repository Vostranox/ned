-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Manual cleanup respects the region. Both cleanup and save preserve protected text.

local t = ned.test
t.scheme "ned-adv360"
local original = "keep  \ncut  \ntwo  words   \nlast\t"
local path = t.file("cleanup.txt", original)
t.open(path)
t.lua [[ ned.opt.whitespace.trim_on_save = false ]]

local function cleanup()
  t.keys "M-x whitespace.cleanup RET"
  t.settle()
end

t.lua [[ ned.view.current():set_selections({ { head = 5, mark = 17 } }, { region = "active" }) ]]
cleanup()
t.expect_text("cleanup.txt", "keep \ncut\ntwo  words   \nlast\t")

t.lua [[ ned.view.current():set_selections({ 0 }) ]]
cleanup()
t.expect_text("cleanup.txt", "keep\ncut\ntwo  words\nlast\n")
t.keys "M-x undo.undo RET"
t.eq(t.buffer("cleanup.txt"), "keep \ncut\ntwo  words   \nlast\t", "one undo for the buffer cleanup")
local f = assert(io.open(path, "rb"))
t.eq(f:read("a"), original, "cleanup leaves the file on disk alone")
f:close()

t.open(t.file("cleanup.md", "hard  \nbreak  "))
cleanup()
t.eq(t.buffer("cleanup.md"), "hard  \nbreak  \n", "Markdown keeps its hard line breaks")

t.lua [[
  ned.opt.whitespace.trim_skip_modes = {}
  ned.opt.whitespace.final_newline = false
  local b = ned.buffer.current()
  b:delete(b:len() - 1, b:len())
]]
cleanup()
t.eq(t.buffer("cleanup.md"), "hard\nbreak", "both cleanup options apply to the command")

local protected = "a  \rb  \r"
local guarded = t.file("guarded.txt", protected)
t.open(guarded)
t.lua [[
  ned.opt.whitespace.trim_on_save = true
  local b = ned.buffer.current()
  b:set_span(1, 3, {read_only=true})
  b:insert(4, "x")
]]
local edited = "a  \nxb  \n"
cleanup()
t.expect_text("guarded.txt", edited)
t.keys "M-x file.save RET"
t.settle()
t.expect_text("guarded.txt", edited)
local disk = assert(io.open(guarded, "rb"))
t.eq(disk:read("a"), "a  \rxb  \r", "a save keeps the protected bytes and the other untrimmed line")
disk:close()
