-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- A recovery copy needs a fresh diff if the file or buffer changes during confirmation.

local t = ned.test
t.scheme "ned-adv360"

local function asks(question)
  return t.screen():gsub("\n", ""):find(question, 1, true) ~= nil
end

local function recover()
  t.lua [[ ned.spawn(function() ned.command.run("file.recover_session") end) ]]
  t.settle()
end

local file = t.file("work/notes.txt", "saved\n")
local session = t.lua [[ return ned.dirs.state ]] .. "/recover/20261111T101010.000000000Z-0123456789abcdef"
t.file(session .. "/01-notes.txt", "saved\nunsaved line\n")
t.file(
  session .. "/MANIFEST",
  "# copy\tbuffer\tfile\tencoding\tbom\teol\twas\tdisk (copies are UTF-8 with LF line endings, as ned held them)\n"
    .. "01-notes.txt\tnotes.txt\t"
    .. (file:gsub("\\", "\\\\"))
    .. "\tUTF-8\t-\tLF\t-\t-\n"
)

recover()
t.ok(asks "Restore the copy of", "the question is asked: " .. t.screen())
t.file("work/notes.txt", "theirs, and longer\n")
t.keys "y"
t.settle()
t.expect_echo_match "changed since its diff"
t.eq(t.buffer "notes.txt", "theirs, and longer\n", "the newer text stays")

recover()
t.ok(asks "Restore the copy of", "the copy still waits: " .. t.screen())
t.lua [[ ned.buffer.get("notes.txt"):insert("typed ") ]]
t.keys "y"
t.settle()
t.expect_echo_match "changed since its diff"
t.eq(t.buffer "notes.txt", "typed theirs, and longer\n", "the typed text stays")

recover()
t.ok(t.buffer("Recover"):find("-typed theirs", 1, true), "the diff is against the buffer: " .. t.buffer "Recover")
t.keys "y"
t.settle()
t.eq(t.buffer "notes.txt", "saved\nunsaved line\n", "the copy's text, once its diff was read")
t.expect_echo_match "1 restored %(not saved%), 0 deleted, 0 kept"
local shown = t.lua [[
  local shown = {}
  for _, w in ipairs(ned.window.list()) do shown[#shown + 1] = w.role .. " " .. w.buffer.name end
  return table.concat(shown, ", ")
]]
t.eq(shown, "window notes.txt, popup Recover", "the file is in the window, beside its diff")
