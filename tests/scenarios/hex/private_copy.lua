-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox
-- ext: proc, watch

local t = ned.test
if t.windows then return end
t.scheme "emacs"
local file = t.file("raw.bin", "\xffbytes")
t.eq(t.proc.run("chmod", "600", file).code, 0)
t.open(file)
t.settle()
t.keys "M-x hex.mode RET"
t.settle()
t.keys "C-x C-w copy.bin RET"
t.settle()
local copy = file:gsub("raw%.bin$", "copy.bin")
t.eq(t.stat(copy).mode, "600", "a new Hex copy keeps the source private")

assert(os.remove(copy))
t.lua [[ ned.view.current():set_selections({ 10 }) ]]
t.keys "4 1 C-x C-s"
t.settle()
t.eq(t.stat(copy).mode, "600", "saving a deleted Hex file keeps it private")
local saved = assert(io.open(copy, "rb"))
t.eq(saved:read("a"), "Abytes")
saved:close()

local gone = t.file("gone.txt", "private\n")
t.eq(t.proc.run("chmod", "600", gone).code, 0)
t.open(gone)
t.settle()
assert(os.remove(gone))
t.ext("watch", "inject", gone, "removed")
t.settle()
t.expect_messages "gone%.txt was deleted on disk"
t.keys "M-x hex.mode RET"
t.settle()
t.keys "C-x C-w restored.txt RET"
t.settle()
local restored = gone:gsub("gone%.txt$", "restored.txt")
t.eq(t.stat(restored).mode, "600", "a deleted file keeps its last known permissions")
