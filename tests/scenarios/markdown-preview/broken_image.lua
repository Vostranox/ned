-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: pointer

-- Markdown image errors update when a missing, invalid or oversized file changes.

local t = ned.test
t.scheme "ned-adv360"
t.file("README.md", "![Diagram](diagram.png)\n\nFollowing paragraph.\n")
t.open "README.md"
t.keys "M-x markdown.preview RET"
t.settle()

local function preview()
  return t.lua [[
    for _, v in ipairs(ned.window.list()) do
      if v.buffer.name == "README.md preview" then return v:screen_text() end
    end
    return ""
  ]]
end

local function reopen()
  t.keys "M-x markdown.preview RET"
  t.keys "M-x markdown.preview RET"
  t.settle()
end

local failed = preview()
local before, after = failed:match("^(.-)Cannot show image[^\n]*\n(.*)")
t.ok(before and before:find("Diagram", 1, true), failed)
t.ok(after and after:match("^%s*Following paragraph"), failed)
local picture = assert(io.open(t.root() .. "/tests/data/images/gradient.png", "rb"))
local bytes = picture:read("a")
local diagram = t.file("diagram.png", bytes)
picture:close()
reopen()
local repaired = preview()
t.ok(repaired:find("Diagram", 1, true), repaired)
t.ok(not repaired:find("Cannot show image", 1, true), repaired)

-- The picture alone is taller than this window.
t.resize(160, 10)
t.settle()
local function wheel(by)
  for _ = 1, 4 do
    t.ext("pointer", "notch", by, 0, { buffer = "README.md preview" })
  end
end
wheel(1)
t.ok(preview():find("Following paragraph", 1, true), preview())
wheel(-1)
t.ok(preview():find("Diagram", 1, true), preview())

assert(os.remove(diagram))
t.lua [[ local b = ned.buffer.get("README.md") b:insert(b:len(), "\nMore text that wraps at twenty columns.\n") ]]
t.settle()
local gone = preview()
t.ok(gone:find("Cannot show image", 1, true), gone)

-- A sparse file one byte over the encoded size limit fails before decoding.
local limit = 64 * 1024 * 1024
local large = assert(io.open(diagram, "wb"))
assert(large:seek("set", limit))
assert(large:write("\0"))
large:close()
reopen()
local function picture_rows()
  return t.lua [[
    local b = ned.buffer.get("README.md preview")
    return ned.decor.namespace("image.inline"):get(b)[1].text
  ]]
end
local error_row = picture_rows()
t.ok(error_row:find("more than " .. limit .. " bytes", 1, true), error_row)

local function save_as(path)
  t.lua(([[ ned.spawn(function() ned.command.run("file.write", { %q }) end) ]]):format(path))
  t.eq(t.lua "return ned.buffer.current().path", path)
end

-- Queue a second layout within the render debounce. The move must update the
-- picture before the manual clock lets the pending render run.
local moved = t.file("new/diagram.png", bytes)
local copy = moved:gsub("diagram%.png$", "README.md")
t.lua [[ ned.opt.markdown.preview_width = 40 ]]
local wide = t.buffer("README.md preview")
t.lua [[ ned.opt.markdown.preview_width = 20 ]]
save_as(copy)
t.eq(t.buffer("README.md preview"), wide, "the narrow layout is still pending")
t.ok(picture_rows():find("\n", 1, true), "the picture replaces the error row immediately")
t.settle()
t.ok(t.buffer("README.md preview") ~= wide, "the paragraph wrapped")
t.ok(picture_rows():find("\n", 1, true), "the pending render keeps the new picture")
t.keys "C-x o"
t.settle()
t.eq(t.lua "return ned.buffer.current().name", "README.md preview")
t.lua [[ ned.spawn(function() ned.command.run("markdown.open_link", { "diagram.png" }) end) ]]
t.settle()
t.eq(t.lua "return ned.buffer.current().path", moved, "the link opens the picture beside the copy")

-- Moving back as plain text leaves no Markdown tree to render.
t.open(copy)
t.settle()
save_as(diagram:gsub("diagram%.png$", "brief.txt"))
t.settle()
t.eq(t.lua "return ned.buffer.current().mode", "text")
t.eq(picture_rows(), error_row, "the picture follows the source even after a mode change")
