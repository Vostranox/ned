-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- A Lua picker previews candidates with file targets and returns the selected text to its caller.

local t = ned.test
t.area_keys()
local notes = t.file("notes.txt", "first line\nsecond line\n")
local ok, err = t.config(string.format([[
  ned.picker.define {
    name = "places", prompt = "Place: ", layout = "picker", sort = "store",
    source = ned.source.static {
      name = "places", category = "location",
      items = { { text = "notes.txt", file = %q }, "nothing here" },
    },
  }
  ned.command.define("test.places", {
    doc = "Pick a place and insert it.",
    run = function(cx) cx.buffer:insert("<" .. ned.picker.open("places") .. ">") end,
  })
  ned.keymap.set("global", "<f5>", "test.places")
]], notes))
t.ok(ok, err)

local function previewed()
  return t.lua [[
    for _, v in ipairs(ned.view.list()) do
      if v.role == "float" and v.buffer.name:find("preview", 1, true) then return v.buffer.name end
    end
    return nil
  ]]
end

t.keys "<f5>"
local list = t.buffer("picker")
t.ok(list:find("^1/2%s+Place: "), "the prompt line: count and label: " .. list)
t.ok(list:find("\nnotes.txt", 1, true), "the candidates under it")
t.advance(50)
t.eq(previewed(), "preview: notes.txt", "the candidate's `file`")
t.keys "<down>"
t.eq(previewed(), "picker-preview", "a candidate without a target previews nothing")
t.keys "<up> RET"
t.expect_text("scratch", "<notes.txt>")
