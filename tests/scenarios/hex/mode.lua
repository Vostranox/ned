-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- The hex view shows the bytes a save would write, including unsaved edits and line endings.

local t = ned.test
t.area_keys()
t.config [[
  ned.keymap.set("global", "<f9>", "hex.mode")
]]

local blob = t.file("data/blob.bin", "\x80\x81abc\xff")
t.open(blob)
t.settle()
t.expect_echo_match "/blob%.bin is not valid UTF%-8 .*: it shows raw and read%-only; C%-x RET f reopens it in its encoding, <f9> shows its bytes$"
local raw = t.buffer("blob.bin")

t.keys "<f9>"
t.settle()
t.eq(t.lua "return ned.buffer.current().name", "blob.bin (hex)", "hex.mode shows the view")
local function row(hex, text)
  return hex .. (" "):rep(51 - #hex) .. text
end
t.eq(t.buffer("blob.bin (hex)"), row("00000000: 8081 6162 63ff", "..abc.") .. "\n", "the file's bytes")
t.eq(t.buffer("blob.bin"), raw, "the buffer is not converted")

t.keys "C-c C-c"
t.settle()
t.eq(t.lua "return ned.buffer.current().name", "blob.bin", "C-c C-c (hex.exit) shows the buffer again")

-- Literal text and an escaped byte can look the same in a raw view.
local gone = t.file("data/gone.bin", "\\377\xff")
t.open(gone)
t.settle()
assert(os.remove(gone))
t.ext("watch", "inject", gone, "removed")
t.settle()
t.keys "<f9>"
t.settle()
t.expect_messages "Cannot read .*gone%.bin"
t.eq(t.lua "return ned.buffer.current().name", "gone.bin")
t.expect_text("gone.bin", "\\377\\377")
t.eq(t.buffer("gone.bin (hex)"), nil, "no hex view of the escapes")
t.keys "C-x C-s"
t.settle()
t.ok(not io.open(gone, "rb"), "a save cannot recreate the file from escapes")

local literal = t.file("data/literal.txt", "\\377")
t.open(literal)
t.settle()
assert(os.remove(literal))
t.keys "<f9>"
t.settle()
t.eq(t.buffer("literal.txt (hex)"), row("00000000: 5c33 3737", "\\377") .. "\n")

local letters = t.file("data/letters.txt", "abc")
t.open(letters)
t.settle()
t.keys "<f9>"
t.settle()
t.lua "previous_hex = ned.buffer.current()"
t.keys "C-c C-c"
t.settle()
t.keys "M-> d C-x C-s"
t.settle()
t.keys "<f9>"
t.settle()
t.ok(t.lua "return ned.buffer.current() == previous_hex", "the same hex buffer")
t.eq(t.buffer("letters.txt (hex)"), row("00000000: 6162 6364 0a", "abcd.") .. "\n", "save adds a final newline")
t.eq(t.lua "return ned.buffer.current().modified", false)

local snapshot = t.file("data/snapshot.txt", "abcd")
t.open(snapshot)
t.settle()
t.lua [[ ned.buffer.current():replace(0, 1, "x") ]]
t.keys "<f9>"
t.settle()
t.eq(t.lua "return ned.buffer.current():text()", row("00000000: 7862 6364", "xbcd") .. "\n")
t.lua(([[ ned.spawn(function() ned.command.run("hex.find_file", { %q }) end) ]]):format(snapshot))
t.settle()
t.eq(t.lua "return ned.buffer.current():text()", row("00000000: 6162 6364", "abcd") .. "\n")

-- A change to the encoding alone also changes the bytes.
t.open(t.file("data/bom.txt", "A\n"))
t.keys "<f9>"
t.settle()
t.lua "previous_hex = ned.buffer.current()"
t.keys "C-c C-c"
t.settle()
t.lua [[ ned.spawn(function() ned.command.run("file.set_encoding", { "UTF-8 with BOM" }) end) ]]
t.settle()
t.eq(t.lua "return ned.buffer.current().modified", false)
t.keys "<f9>"
t.settle()
t.ok(t.lua "return ned.buffer.current() == previous_hex", "the clean view is refreshed")
t.eq(t.buffer("bom.txt (hex)"), row("00000000: efbb bf41 0a", "...A.") .. "\n")
t.type "4"
t.keys "C-c C-c"
t.settle()
t.keys "<f9>"
t.settle()
t.ok(t.lua "return ned.buffer.current() == previous_hex", "the byte edit stays in the same view")
t.eq(t.buffer("bom.txt (hex)"), row("00000000: 4fbb bf41 0a", "O..A.") .. "\n")
t.keys "C-/"
t.settle()

local notes = t.file("data/notes.txt", "hi\n")
t.open(notes)
t.settle()
t.keys "M->"
t.type "é"
t.keys "<f9>"
t.settle()
t.eq(t.buffer("notes.txt (hex)"):match("^[^\n]*"), row("00000000: 6869 0ac3 a9", "hi..."), "the unsaved é in UTF-8")

t.lua "ned.view.current():set_selections({ 10 })"
t.type "4"
t.keys "C-x k RET"
t.settle()
t.keys "n"
t.settle()
t.eq(t.lua "return ned.buffer.current().name", "notes.txt (hex)", "the view stays")
t.keys "C-x k RET y"
t.settle()
t.eq(t.buffer("notes.txt (hex)"), nil, "yes discards the bytes")

local mixed = t.file("data/mixed.txt", "a\r\nb\r\nc\r\nd\n")
t.open(mixed)
t.settle()
t.type "x"
t.keys "<f9>"
t.settle()
t.eq(t.buffer("mixed.txt (hex)"):match("^[^\n]*"), row("00000000: 7861 0d0a 620d 0a63 0d0a 640a", "xa..b..c..d."))
