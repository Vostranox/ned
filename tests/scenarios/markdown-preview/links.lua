-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Markdown preview links navigate to headings or open their targets.
-- ext: pointer

local t = ned.test
t.scheme "ned-adv360"

local filler = {}
for i = 1, 30 do
  filler[#filler + 1] = ("Filler paragraph number %d."):format(i)
end
t.file("README.md", table.concat({
  "# Links",
  "",
  "Jump to [the table](#the-table), read [the notes][notes] or see ![a logo](logo.png).",
  "",
  table.concat(filler, "\n\n"),
  "",
  "## The table",
  "",
  "| a | b |",
  "|---|---|",
  "| 1 | 2 |",
  "",
  "[notes]: docs/notes.md",
  "",
}, "\n"))
t.file("docs/notes.md", "# Notes\n")
local root = t.root()
local picture = assert(io.open(root .. "/tests/data/images/gradient.png", "rb"))
t.file("logo.png", picture:read("a"))
picture:close()
t.open "README.md"
t.settle()
t.keys "M-x markdown.preview RET"
t.settle()

local preview = "README.md preview"

local function find(text)
  return t.lua(([[
    for _, v in ipairs(ned.window.list()) do
      if v.buffer.name == %q then
        local row = 0
        for line in (v:screen_text() .. "\n"):gmatch("([^\n]*)\n") do
          local col = line:find(%q, 1, true)
          if col then return row .. " " .. (col - 1) end
          row = row + 1
        end
      end
    end
    return ""
  ]]):format(preview, text))
end

local function click(text, clicks)
  local at = find(text)
  local row, col = at:match("^(%d+) (%d+)$")
  t.ok(row, text .. " shows in the preview:\n" .. t.screen())
  t.click { buffer = preview, row = tonumber(row), col = tonumber(col) + 1, clicks = clicks }
  t.settle()
end

t.lua [[
  _G.opened = 0
  ned.on("command.post", function(ev)
    if ev.command == "markdown.open_link" then _G.opened = _G.opened + 1 end
  end)
]]

local function top_line()
  return t.lua(([[
    for _, v in ipairs(ned.window.list()) do
      if v.buffer.name == %q then return (v:screen_text():match("^[^\n]*")) end
    end
  ]]):format(preview))
end

t.ok(t.buffer(preview):find("read the notes", 1, true), "a reference link:\n" .. t.buffer(preview))
t.ok(t.buffer(preview):find("[image: a logo]", 1, true), "a picture:\n" .. t.buffer(preview))
t.eq(find("The table"), "", "the heading is below the window at first")

click("the table")
t.ok(top_line():find("The table", 1, true), "the anchor's heading at the top: " .. top_line())

t.eq(t.lua "return ned.buffer.current().name", preview, "the click selected the preview's window")
t.keys "M-x move.buffer_start RET"
t.settle()
t.lua [[ _G.opened = 0 ]]
click("the notes")
t.eq(t.lua "return ned.buffer.current().name", "notes.md", "the file visited in the source's window")
t.ok(t.lua(("return ned.buffer.get(%q) ~= nil"):format(preview)), "the preview stays")
click("the notes", 2)
t.eq(t.lua "return _G.opened", 1, "a double click opens the link once")

click("[image: a logo]")
t.eq(t.lua "local b = ned.buffer.get('logo.png') return b and b.mode", "image", "the picture visited in image-mode")
