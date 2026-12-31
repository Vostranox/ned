-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- ext: git

-- History distinguishes a non-UTF-8 path from another path with the same display name.
local t = ned.test
if t.windows then return end
t.lua [[ ned.opt.git.gutter = false; ned.opt.git.diff_text = "git" ]]
local g = dofile(t.root() .. "/tests/data/git/prompt-at-point.lua")
local names = { bytes = "src/file-" .. string.char(255), text = "src/file-\u{FFFD}" }
local function write(name, text)
  local file = io.open(g.dir .. "/" .. name, "wb")
  if not file then return false end
  assert(file:write(text))
  file:close()
  return true
end
g.git("reset", "-q", "--hard")
-- macOS refuses file names that are not UTF-8.
if not write(names.bytes, "bytes one\n") then return end
write(names.text, "text one\n")
g.git("add", "src")
g.git("commit", "-qm", "Add both")
local first = g.git("rev-parse", "--short", "HEAD")
write(names.bytes, "bytes two\n")
g.git("commit", "-qam", "Change the bytes")
write(names.text, "text two\n")
g.git("commit", "-qam", "Change the text")
write(names.bytes, "bytes three\n")
write(names.text, "text three\n")

local function shows(text, what)
  g.wait(function() return t.buffer(t.lua "return ned.buffer.current().name") == text end, what)
end
local function status_at(line)
  t.keys "C-x g"
  t.ok(t.git.wait(20000))
  t.keys "g"
  t.ok(t.git.wait(20000))
  t.keys "M-4"
  t.ok(t.git.wait(20000))
  g.point("demo", line)
end
for name, contents in pairs({ [names.bytes] = "bytes", [names.text] = "text" }) do
  status_at("-" .. contents .. " two")
  t.keys "RET"
  shows(contents .. " two\n", "the staged version")
  g.command("git.blob_previous")
  shows(contents .. " one\n", "the version before it")
  t.ok(t.lua("return ned.buffer.current().name"):find(first, 1, true), "of the commit before")
  g.command("git.blob_next")
  shows(contents .. " two\n", "the next version")
  g.command("git.blob_visit_file")
  shows(contents .. " three\n", "the file " .. name)
end

status_at "+bytes three"
t.keys "RET"
shows("bytes three\n", "the file")
g.git("add", "src")
t.lua [[ ned.opt.git.gutter = true ]]
t.ok(t.git.wait(20000))
g.command("git.hunk_compare")
g.wait(function()
  return t.lua [[
    local shown = {}
    for _, w in ipairs(ned.window.list()) do shown[w.buffer:text(0, w.buffer:len())] = true end
    return shown["bytes two\n"] and shown["bytes three\n"]
  ]]
end, "the versions of the file itself")
