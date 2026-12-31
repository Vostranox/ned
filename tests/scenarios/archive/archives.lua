-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Visiting an archive lists its members. Unreadable archives fall back to a file visit.
-- ext: proc

local t = ned.test
t.area_keys()

local inside = t.file("src/notes/readme.txt", "inside\n")
local src = inside:match("^(.*)/notes/readme%.txt$")
local packed = src .. "/../packed.tar.gz"
t.eq(t.proc.fixture(t.tar(), "-czf", packed, "-C", src, "notes").code, 0, "tar packs")
local broken = t.file("broken.zip", "not an archive\n")
local blob = t.file("blob.bin", "\x80\x81abc\xff")

local function text()
  return t.lua [[ local b = ned.buffer.current() return b:text(0, b:len()) ]]
end

t.keys "C-x C-f"
t.keys "C-a C-k"
t.type(packed)
t.keys "RET"
t.settle()
t.eq(t.lua [[ return ned.buffer.current().mode ]], "archive", "the archive's listing")
t.ok(text():find("notes", 1, true), "its members:\n" .. text())
t.keys "RET"
t.settle()
t.ok(text():find("readme.txt", 1, true), "a directory of the archive:\n" .. text())

t.lua(([[ ned.spawn(function() _G.visited = ned.buffer.visit(%q).mode end) ]]):format(packed))
t.settle()
t.eq(t.lua "return visited", "archive", "find-file-noselect lists it")

t.keys "C-x C-f"
t.keys "C-a C-k"
t.type(broken)
t.keys "RET"
t.settle()
t.eq(text(), "not an archive\n", "visited as a file")
t.ok((t.buffer("Messages") or ""):find("it is visited as a file", 1, true), t.buffer("Messages") or "")

t.keys "C-x C-f"
t.keys "C-a C-k"
t.type(blob)
t.keys "RET"
t.settle()
t.expect_echo_match "blob%.bin is .*: it shows raw and read%-only; C%-x RET f reopens it in its encoding, M%-x hex%.mode shows its bytes$"
