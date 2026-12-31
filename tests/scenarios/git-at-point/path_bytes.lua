-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- ext: git
-- File prompts and saved patches preserve the exact bytes of a historical path.

local t = ned.test
local g = dofile(t.root() .. "/tests/data/git/prompt-at-point.lua")
if t.windows then return end
local path = "src/file-" .. string.char(255)
local other = "src/file-�"
local function write(file, content)
  local f = assert(io.open(g.dir .. "/" .. file, "wb"))
  assert(f:write(content))
  f:close()
end
local function read(file)
  local f = assert(io.open(g.dir .. "/" .. file, "rb"))
  local contents = f:read("*a")
  f:close()
  return contents
end
-- macOS refuses file names that are not UTF-8. There the path is only in the commit.
local on_disk = io.open(g.dir .. "/" .. path, "wb")
if on_disk then on_disk:close() end
g.git("reset", "-q")
write(other, "other file\n")
g.git("add", "src")
local staged = t.proc.run("sh", "-c", [[cd "$1" && blob=$(printf 'original bytes\n' | git hash-object -w --stdin) &&
  printf '100644 %s\tsrc/file-\377\n' "$blob" | git update-index --add --index-info]], "sh", g.dir)
t.eq(staged.code, 0, staged.stderr)
g.git("commit", "-qm", "Add byte paths")
if on_disk then write(path, "changed bytes\n") end
write(other, "keep other changes\n")
g.command("git.log_current")
g.point("log: demo", "Add byte paths")
t.keys "RET"
g.point("revision: demo", "+original bytes")
t.keys "X f"
g.selected([["src/file-\377"]])
t.keys "RET"
g.selected(g.git("rev-parse", "HEAD"))
t.keys "RET"
g.wait(function() return (t.buffer("Minibuf-1") or ""):find("discarding uncommitted changes", 1, true) end,
  "Asked about the selected file")
t.keys "y"
if on_disk then
  g.wait(function() return read(path) == "original bytes\n" end, "Restored the original path bytes")
else
  g.wait(function() return tostring(t.echo()):find("unable to create file src/file-.*Illegal byte sequence") end,
    "Git was asked for the original path bytes")
end
t.eq(read(other), "keep other changes\n", "The UTF-8 lookalike kept its local contents")

g.point("revision: demo", "+original bytes")
g.command("git.log_file")
g.selected([["src/file-\377"]])
t.keys "RET"
g.wait(function()
  local current = t.lua "local s = ned.picker.session(); return s and s.current"
  return current and current:find("Add byte paths", 1, true)
end, "The file log selected the commit containing the original path")
t.keys "RET"
g.wait(function()
  local diff = t.buffer("revision: demo") or ""
  return diff:find("+original bytes", 1, true) and not diff:find("+other file", 1, true)
end, "The commit diff was limited to the exact path")

g.command("git.patch_save")
g.wait(function() return t.screen():find("Write patch file", 1, true) end, "the patch file prompt")
t.type "selected.patch"
t.keys "RET"
g.wait(function()
  local patch = io.open(g.dir .. "/selected.patch", "rb")
  if not patch then return false end
  local text = patch:read("a")
  patch:close()
  return text:find("+original bytes", 1, true) and not text:find("+other file", 1, true)
end, "the saved patch contains only the selected file")
