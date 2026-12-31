-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Toggling a Markdown preview opens and closes the pane belonging to the source buffer.

local t = ned.test
t.scheme "ned-adv360"
t.file("notes.txt", "plain text\n")
t.file("README.md", "# Title\n\nWords.\n")

local preview = "README.md preview"
local function exists()
  return t.lua(("return ned.buffer.get(%q) ~= nil"):format(preview))
end
local function windows()
  return t.lua "return #ned.window.list()"
end

t.open "notes.txt"
t.settle()
t.keys "M-x markdown.preview"
t.settle()
t.eq(t.lua "return ned.picker.session().current", nil, "plain text has no Markdown preview")
t.keys "<f6> RET"
t.settle()
t.ok(t.echo():find("Not a Markdown buffer", 1, true), "a text buffer: " .. t.echo())

t.open "README.md"
t.settle()
t.eq(windows(), 1, "one window")
t.keys "M-x markdown.preview RET"
t.settle()
t.eq(windows(), 2, "the preview beside the source")
t.ok(exists(), "the preview's buffer")

t.keys "M-x markdown.preview RET"
t.settle()
t.eq(windows(), 1, "run again, it closes")
t.ok(not exists(), "its buffer killed")

t.keys "M-x markdown.preview RET"
t.settle()
t.keys "C-x o"
t.settle()
t.eq(t.lua "return ned.buffer.current().name", preview, "in the preview")
t.keys "M-x markdown.preview RET"
t.settle()
t.eq(windows(), 1, "run in the preview, it closes it")
t.ok(not exists(), "its buffer killed")

t.keys "M-x markdown.preview RET"
t.settle()
t.keys "C-x o"
t.settle()
t.eq(t.lua "return ned.buffer.current().name", preview, "in the preview again")
t.keys "q"
t.settle()
t.eq(windows(), 1, "q quits its window")
t.ok(not exists(), "and kills it")

t.keys "M-x markdown.preview RET"
t.settle()
t.ok(exists(), "open again")
t.lua [[ ned.spawn(function() ned.buffer.get("README.md"):kill() end) ]]
t.settle()
t.ok(not exists(), "killing the source kills the preview")
