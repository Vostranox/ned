-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Invalid UTF-8 opens read-only with escaped bytes until the user chooses an encoding.

local t = ned.test
t.area_keys()
local path = t.file("latin1.txt", "caf\233\n")
t.open "latin1.txt"
t.expect_echo_match "latin1%.txt is not valid UTF%-8 at byte 3"
t.expect_text("latin1.txt", "caf\\351\n")
t.eq(t.lua "return ned.buffer.current().read_only", true, "a raw view is read-only")
t.keys "C-x RET o"
t.expect_echo "Encoding: Binary (read-only)"

t.keys "C-x RET f 1252 RET"
t.expect_text("latin1.txt", "café\n")
t.eq(t.lua "return ned.buffer.current().read_only", false)
t.eq(t.lua "return ned.buffer.current().modified", false, "the reopened text is the file's")
t.keys "C-x RET o"
t.expect_echo "Encoding: Western (Windows 1252), LF line endings"

t.keys "M->"
t.type "déjà\n"
t.keys "C-x C-s"
local file = io.open(path, "rb")
t.eq(file:read("a"), "caf\233\nd\233j\224\n", "saved in the file's encoding")
file:close()

local utf8 = t.file("utf8.txt", "naïve\n")
t.open "utf8.txt"
t.keys "C-x RET f utf-8 SPC bom RET C-x C-s"
file = io.open(utf8, "rb")
t.eq(file:read("a"), "\239\187\191naïve\n", "written with a BOM though the text did not change")
file:close()

-- Converting line endings must respect a read-only visit of a writable file.
local locked = t.file("locked.txt", "one\ntwo\n")
t.lua(([[
  ned.spawn(function()
    ned.command.run("file.find_read_only", { %q })
    converted, refusal = pcall(ned.command.run, "file.set_line_endings", { "CRLF" })
    cr = pcall(ned.command.run, "file.set_line_endings", { "CR" })
    bom = pcall(ned.command.run, "file.set_encoding", { "UTF-8 with BOM" })
  end)
]]):format(locked))
t.settle()
t.eq(t.lua "return converted", false)
t.ok(t.lua "return refusal.message:find('read-only', 1, true) ~= nil")
t.eq(t.lua "return cr", false, "a change to saved bytes alone also needs write access")
t.eq(t.lua "return bom", false, "a read-only visit cannot add a BOM")
t.expect_text("locked.txt", "one\ntwo\n")
t.eq(t.lua "return ned.buffer.current().eol", "LF")
t.eq(t.lua "return ned.buffer.current().modified", false)

t.lua [[
  ned.opt.files.encoding = "utf-16le"
  bad_label = pcall(function() ned.opt.files.encoding = "uft-16le" end)
]]
t.eq(t.lua "return bad_label", false)
t.eq(t.lua "return ned.opt.files.encoding", "utf-16le")
t.lua [[ ned.opt.files.encoding = "UTF-8" ]]

-- CR changes the saved LF even when the buffer needs no edit.
t.open(t.file("protected.txt", "a\nb\n"))
t.lua [[
  ned.buffer.current():set_span(1, 2, {read_only=true})
  ned.spawn(function() protected_cr = pcall(ned.command.run, "file.set_line_endings", {"CR"}) end)
]]
t.settle()
t.eq(t.lua "return protected_cr", false)
t.eq(t.lua "return ned.buffer.current().eol", "LF")

-- A bulk conversion leaves the protected word between the breaks intact.
local many = "a\nword here\n" .. ("a\n"):rep(8192)
t.open(t.file("many.txt", many))
t.lua [[
  ned.buffer.current():set_span(2, 6, {read_only=true})
  ned.spawn(function() ned.command.run("file.set_line_endings", {"CRLF"}) end)
]]
t.settle()
t.expect_text("many.txt", (many:gsub("\n", "\r\n")))
t.eq(t.lua "return (pcall(function() ned.buffer.current():delete(3, 4) end))", false)

local raw = t.file("raw.txt", "caf\233\n")
t.lua(('ned.spawn(function() ned.command.run("file.find_read_only", {%q}) end)'):format(raw))
t.settle()
t.keys "C-x RET f 1252 RET"
t.expect_text("raw.txt", "café\n")
t.eq(t.lua "return ned.buffer.current().read_only", true, "decoding preserves an explicit lock")

for name, eol in pairs({LF = "\n", CRLF = "\r\n"}) do
  local mixed = t.file(name .. ".txt", "one\rtwo\nthree\r\n")
  t.open(mixed)
  t.keys("C-x RET f " .. name .. " RET C-x C-s")
  local saved = assert(io.open(mixed, "rb"))
  t.eq(saved:read("a"), table.concat({"one", "two", "three", ""}, eol), name)
  saved:close()
end
