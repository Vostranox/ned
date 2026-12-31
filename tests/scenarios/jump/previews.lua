-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Only a completed jump enters history. Line and picker previews leave it alone.

local t = ned.test
t.scheme "ned-adv360"

local function point()
  return t.lua "return ned.window.current():selections()[1].head"
end
local function buffer()
  return t.lua "return ned.buffer.current().name"
end

local notes = t.file("notes.txt", ("note\n"):rep(10))
t.file("main.txt", ("main\n"):rep(10))
t.open "main.txt"
-- Clear the jump recorded by the initial file visit.
t.keys "M-x"
t.type "jump.clear"
t.keys "RET"

t.keys "g g"
t.type "7"
t.ok(point() > 0, "the preview moved point")
t.keys "C-g"
t.eq(point(), 0)
t.keys "{"
t.expect_echo "No earlier jump"
t.keys "g g"
t.type "7"
t.keys "RET"
t.eq(point(), 30)
t.keys "{"
t.eq(point(), 0, "one record, from where goto.line started")

local ok, err = t.config(string.format([[
  ned.picker.define {
    name = "places", prompt = "Place: ", layout = "picker", sort = "store",
    source = ned.source.static {
      name = "places", category = "location",
      items = { { text = "notes.txt", file = %q }, { text = "main.txt", file = "main.txt" } },
    },
  }
  ned.command.define("test.place", {
    doc = "Visit a picked place.",
    run = function(cx)
      local picked = ned.picker.open("places")
      local path = picked == "notes.txt" and %q or picked
      ned.window.current():set_buffer(ned.buffer.visit(path))
    end,
  })
  ned.opt.append("jump.commands", "test.place")
  ned.keymap.set("global", "<f5>", "test.place")
]], notes, notes))
t.ok(ok, err)

t.keys "g a"
local here = point()
t.keys "<f5>"
t.advance(50)
t.keys "<down> <up>"
t.keys "C-g"
t.eq(buffer(), "main.txt")
t.eq(point(), here, "quitting the picker leaves point")
t.keys "<f5>"
t.advance(50)
t.keys "RET"
t.eq(buffer(), "notes.txt", "the accepted place")
t.keys "{"
t.eq(buffer(), "main.txt", "back where the picker started")
t.eq(point(), here)
t.keys "{"
t.eq(point(), 0, "the quit picker recorded nothing: next is where `g a` started")
