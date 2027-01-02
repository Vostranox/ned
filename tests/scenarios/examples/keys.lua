-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- The example bindings override global keys and reload a listing in directory mode.

local t = ned.test
t.scheme "emacs"
local ok, err = t.config(t.key_example "keys")
t.ok(ok, err)
t.settle()

local function command(key)
  return t.lua(("return ned.keymap.lookup(%q).cmd"):format(key))
end

t.file(".project", "")
local path = t.file("notes.txt", "one\n")
t.open(path)
t.eq(command "C-z", nil)
t.keys "C-z"
t.expect_text("notes.txt", "one\n")
t.eq(command "C-c f g", "grep.project")

local function picker(key, name)
  t.eq(command(key), name)
  t.keys(key)
  t.settle()
  t.ok(t.lua [[ return ned.picker.session() ~= nil ]], key)
  t.keys "C-g"
end
picker("<f5>", "file.recent")
picker("C-c f f", "project.find_file")
t.eq(command "M-m v h", "compare.with_head")
t.eq(command "M-m v r", "compare.with_revision")
t.resize(120, 40)
t.keys "M-m"
t.settle()
t.eq((t.buffer "key-hints" or ""):match "v → (%S+)", "+Compare", "the title of the new group")
t.keys "C-g"

t.type "X"
t.keys "<f6>"
t.settle()
t.expect_messages "No compilation to repeat"
local file = assert(io.open(path, "r"))
t.eq(file:read("*l"), "Xone", "the first command saved the edit")
file:close()

t.eq(command "C-c U", nil, "uppercase needs a selection")
t.keys "C-a C-SPC C-e"
t.eq(command "C-c U", "case.upcase_region")
t.keys "C-c U"
t.expect_text("notes.txt", "XONE\n")

local dir = t.file("folder/a.txt", ""):match("^(.*)/a%.txt$")
t.lua(([[ listing = ned.dir.open(%q) ]]):format(dir))
t.settle()
t.eq(command "<f5>", "buffer.revert")
t.file("folder/b.txt", "")
t.keys "<f5>"
t.settle()
t.ok(t.lua("return listing:text()"):find("b.txt", 1, true), "the directory was read again")
