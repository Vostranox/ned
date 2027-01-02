-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2027 Vostranox

-- Repeating a picker export must leave an active list edit and its undo intact.

local t = ned.test
t.area_keys()
local path = t.file("tags.txt", "tag\n")
t.open(path)

local ok, err = t.config(([[
  ned.picker.define {
    name = "tags", prompt = "Tags: ", sort = "store",
    source = ned.source.static {
      name = "tags", category = "location",
      items = { { text = "      1:tag", file = %q, line = 1 } },
    },
  }
  ned.command.define("test.tags", {
    doc = "Find a tag.",
    run = function() ned.picker.open("tags") end,
  })
  ned.keymap.set("global", "<f5>", "test.tags")
  ned.keymap.set("prompt", "M-a", "prompt.export")
]]):format(path))
t.ok(ok, err)

local function export()
  t.keys "<f5>"
  t.type "tag"
  t.keys "M-a"
  t.settle()
  return t.lua "return ned.buffer.current().name"
end

local original = export()
t.eq(original, "results: tag")
t.keys "M-a"
t.settle()
t.lua [[
  local list = ned.buffer.current()
  list:insert(list:text():find(":tag", 1, true), "X")
]]
t.settle()
t.expect_text("tags.txt", "Xtag\n")
local edited = t.buffer(original)

local other = export()
t.ok(other ~= original, other)
t.ok(t.buffer(other):find(":tag", 1, true), t.buffer(other))
t.eq(export(), other, "the second list can be reused")
t.expect_text(original, edited)

t.lua [[ ned.list.show(ned.buffer.get("results: tag"), "here") ]]
t.keys "C-c C-k"
t.settle()
t.expect_text("tags.txt", "tag\n")
t.expect_echo "Edits abandoned"
