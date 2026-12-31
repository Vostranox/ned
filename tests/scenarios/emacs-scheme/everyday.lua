-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: clip

local t = ned.test
local default = t.lua [[ return ned.opt.keys.scheme ]]
t.eq(default, "emacs")
t.scheme(default)
t.file(".project", "")
t.open(t.file("start.txt", ""))
local path = t.file("notes.txt", "  red blue\n")

local function press(keys)
  t.keys(keys)
  t.settle()
end

local function point()
  return t.lua [[ return ned.view.current():selections()[1].head ]]
end

press "C-x C-f n o t e s . t x t RET"
t.eq(t.lua [[ return ned.buffer.current().name ]], "notes.txt")
press "C-s r e d RET"
t.eq(point(), 5)
press "M-b"
t.eq(point(), 2)
press "C-SPC M-f M-w"
t.eq(t.ext("clip", "state").ring[1], "red")
press "C-e C-y"
t.expect_text("notes.txt", "  red bluered\n")
press "C-x u"
t.expect_text("notes.txt", "  red blue\n")
press "C-x 2"
t.eq(t.lua [[ return #ned.window.list() ]], 2)
local first = t.lua [[ return ned.window.current().id ]]
press "C-x o"
t.ok(t.lua [[ return ned.window.current().id ]] ~= first, "selected the split")
press "M-m b s"
t.eq(t.lua [[ return ned.buffer.current().name ]], "scratch")
press "C-x C-j"
t.eq(t.lua [[ return ned.buffer.current().mode ]], "dir", "a listing for the folder picker")
press "C-x o M-m w s"
t.eq(t.lua [[ return ned.window.list()[2].id ]], first, "swapped the two windows")
press "C-x 1"
t.eq(t.lua [[ return #ned.window.list() ]], 1)
press "C-e ! C-x C-s"
local file = assert(io.open(path, "rb"))
t.eq(file:read("*a"), "  red blue!\n")
file:close()

t.resize(120, 40)
press "M-m"
local hints = t.buffer("key-hints") or ""
for key, group in pairs {
  a = "Agents", b = "Buffers", c = "Compile", d = "Folders", e = "Edit",
  f = "Files", g = "Git", i = "Pins", k = "Cursors", l = "Live",
  p = "Project", r = "Replace", s = "Search", t = "Terminals", w = "Windows",
} do
  t.eq(hints:match(key .. " → (%S+)"), "+" .. group, hints)
end
press "m"
t.eq(point(), 2)
for key, command in pairs {
  ["M-m d j"] = "dir.jump_dwim",
  ["M-m i l"] = "pin.list",
  ["M-m p f"] = "file.find_project",
  ["M-m s h"] = "grep.here",
} do
  t.eq(t.lua(("return ned.keymap.lookup(%q).cmd"):format(key)), command, key)
  press(key)
  t.ok(t.lua [[ return ned.picker.session() ~= nil ]], key)
  press "C-g"
  t.eq(point(), 2)
end
t.eq(t.lua [[ return ned.modal.current() ]], "modeless")
t.expect_text("notes.txt", "  red blue!\n")
press "M-m e d"
t.expect_text("notes.txt", "  red blue!\n  red blue!\n")
press "M-< M-m r a r e d RET t a n RET"
t.expect_text("notes.txt", "  tan blue!\n  tan blue!\n")

t.open(t.file("lines.txt", "a\nb\nc\nd\ne\nf\n"))
t.keys "C-n C-n C-> C-< M-m k n n p"
local cursors = t.lua [[ return ned.view.current():selections() ]]
t.eq(#cursors, 3)
t.eq(cursors[1].head, 0, "skipped back to a")
t.eq(cursors[3].head, 10, "skipped ahead twice to f")
press "u U x n"
t.eq(t.ext("clip", "state").count, 1, "removed both extra cursors")
t.expect_text("lines.txt", "a\nb\nxnc\nd\ne\nf\n")
