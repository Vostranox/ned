-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- An encoding change alone counts as an unsaved edit.

local t = ned.test
t.area_keys()
t.lua [[ ned.opt.server.persistent = false ]]
t.config [[
  ned.keymap.set("global", "<f5>", "buffer.kill_current")
  ned.keymap.set("global", "<f6>", "file.save_some")
  ned.keymap.set("global", "<f7>", "editor.exit")
]]
local path = t.file("notes.txt", "one\n")
t.open "notes.txt"
t.lua [[ ned.spawn(function() ned.command.run("file.set_encoding", { "utf-16le" }) end) ]]
t.settle()
t.expect_echo "The buffer is saved in UTF-16 LE with BOM from now on"
t.eq(t.lua "return ned.buffer.get('notes.txt').modified", false, "the text did not change")

-- The path determines where the question wraps.
local function asks(question)
  return t.screen():gsub("%s", ""):find(question:gsub("%s", ""), 1, true) ~= nil
end

t.keys "<f5>"
t.settle()
t.ok(asks "Buffer notes.txt modified; kill anyway? (y, n, s)", "a kill asks: " .. t.screen())
t.keys "n"
t.settle()
t.ok(t.lua "return ned.buffer.get('notes.txt') ~= nil", "`n` keeps the buffer")

t.keys "<f7> n y"
t.settle()
t.ok(asks "notes.txt? (y, n, !, ., q)", "the exit offers the file for saving: " .. t.screen())
t.keys "n y"
t.settle()
t.ok(asks "1 unsaved (notes.txt); exit anyway? (y or n)", "then names it unsaved: " .. t.screen())
t.keys "n"
t.settle()

t.keys "<f6>"
t.settle()
t.ok(asks "notes.txt? (y, n, !, ., q)", "file.save_some offers it: " .. t.screen())
t.keys "y"
t.settle()
local file = io.open(path, "rb")
t.eq(file:read("a"), "\255\254o\0n\0e\0\n\0", "written in UTF-16 LE with its BOM")
file:close()
t.keys "<f6>"
t.settle()
t.expect_echo "(No files need saving)"
