-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Moving the source must leave an exported preview and its edits alone.
local t = ned.test
t.scheme "ned-adv360"
local source = t.file("brief.md", "A **short** note.\n")
local sibling = t.file("new/notes.md", "")
local function save_as(path)
  t.lua(([[ ned.spawn(function() ned.command.run("file.write", { %q }) end) ]]):format(path))
  t.settle()
  t.eq(t.lua "return ned.buffer.current().path", path)
end

t.open(source)
t.settle()
t.keys "M-x markdown.preview RET"
t.settle()
t.keys "C-x o"
t.eq(t.lua "return ned.buffer.current().name", "brief.md preview")
save_as(source:gsub("brief%.md$", "export.txt"))
local dir = t.lua "return ned.buffer.current().dir"
t.lua [[
  local b = ned.buffer.current()
  b.read_only = false
  b:insert(0, "Annotation\n")
]]
local annotated = t.buffer("export.txt")
t.ok(annotated:find("Annotation", 1, true))
t.keys "C-x o"
t.eq(t.lua "return ned.buffer.current().path", source)
save_as(sibling:gsub("notes%.md$", "brief.md"))
t.eq(t.buffer("export.txt"), annotated)
t.eq(t.lua [[ return ned.buffer.get("export.txt").dir ]], dir)

-- A hand-edited preview also keeps its text without an export.
t.keys "M-x markdown.preview RET"
t.settle()
t.lua [[
  local b = ned.buffer.get("brief.md preview")
  b.read_only = false
  b:insert(0, "Second note\n")
]]
save_as(source:gsub("brief%.md$", "another.md"))
t.ok(t.buffer("brief.md preview"):find("Second note", 1, true))
