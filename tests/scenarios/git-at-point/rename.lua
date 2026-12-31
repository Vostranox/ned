-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- ext: git
-- The rename prompt decodes quoted filenames before updating the index and buffer.

local t = ned.test
local g = dofile(t.root() .. "/tests/data/git/prompt-at-point.lua")
g.dir = g.dir:gsub("\\", "/")
local file = "one,two.txt"
t.file(g.dir .. "/" .. file, "contents\n")
g.git("add", file)
t.open(g.dir .. "/" .. file)
g.command("git.file_rename")
g.wait(function() return t.screen():find([["one\054two.txt"]], 1, true) end, "Started with the quoted filename")
t.keys "<end> <left>"
t.type ".new"
t.keys "RET"
g.wait(function() return t.lua [[ return ned.buffer.current().name ]] == file .. ".new" end,
  "Visited the decoded path after renaming")
t.eq(g.git("show", ":" .. file .. ".new"), "contents")
t.eq(g.git("ls-files", "--", file), "")
t.ok(not (t.echo() or ""):find("was deleted on disk", 1, true), "the old name moved")

local name = file .. ".new"
local function rename_into(dir)
  g.command("git.file_rename")
  g.wait(function() return t.screen():find("Rename .+ to file") end, "Rename prompt")
  t.keys "<home> C-k"
  t.type(dir)
  t.keys "RET"
end

t.file(g.dir .. "/blocked/" .. name .. "/child", "")
rename_into("blocked")
g.wait(function() return (t.echo() or ""):find("is a directory", 1, true) end, "Refused a directory collision")
t.eq(t.lua "return ned.buffer.current().path", g.dir .. "/" .. name)
t.eq(g.git("show", ":" .. name), "contents")

t.file(g.dir .. "/archive/.keep", "")
rename_into("archive")
g.wait(function() return t.lua "return ned.buffer.current().path" == g.dir .. "/archive/" .. name end,
  "The buffer follows the file into the directory")
t.eq(g.git("show", ":archive/" .. name), "contents")

rename_into("src")
local child = "src/" .. name
g.wait(function() return t.lua("return ned.buffer.current().path") == g.dir .. "/" .. child end,
  "The buffer visits the file inside the directory")
t.eq(g.git("show", ":" .. child), "contents")
t.ok(not (t.echo() or ""):find("was deleted on disk", 1, true), "the file moved into src")

local spaced = t.windows and " spaced" or " spaced "
rename_into(spaced)
g.wait(function() return g.git("ls-files", "--", spaced):find("spaced", 1, true) end, "Kept outer spaces")
t.eq(g.git("show", ":" .. spaced), "contents")
