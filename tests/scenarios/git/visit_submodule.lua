-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git, proc

-- Visiting a submodule diff opens the submodule directory if it exists.
local t = ned.test
t.lua [[ ned.opt.git.gutter = false ]]
local g = assert(loadfile(t.root() .. "/tests/data/git/prompt-at-point.lua"))("super")
local sub = g.dir .. "/sub"
local function commit(text)
  t.file(sub .. "/README", text .. "\n")
  local out = t.git.git(sub, "commit", "-qam", text)
  t.eq(out.code, 0, out.stderr)
  return (t.git.git(sub, "rev-parse", "HEAD").stdout:gsub("%s+$", ""))
end
local old = g.git("rev-parse", "HEAD:sub")
local staged = commit("Staged")
g.git("add", "sub")
local new = commit("Unstaged")

local function status()
  t.keys "M-x git.status_dwim RET"
  t.ok(t.git.wait(20000))
  t.keys "g"
  t.ok(t.git.wait(20000))
  t.keys "M-4"
  t.ok(t.git.wait(20000))
end
local function current()
  return t.lua "return ned.buffer.current().name"
end
local function in_folder(what)
  g.wait(function() return current() == "sub/" end, what .. ": " .. current())
end

for _, line in ipairs({ "-Subproject commit " .. old, "+Subproject commit " .. staged,
  "-Subproject commit " .. staged, "+Subproject commit " .. new }) do
  t.open(g.dir .. "/README")
  status()
  g.point("super", line)
  t.keys "RET"
  in_folder(line)
end

local function find_file(revision)
  t.open(g.dir .. "/README")
  g.command("git.find_file")
  g.selected("main")
  t.type(revision)
  g.selected(revision)
  t.keys "RET"
  g.wait(function() return t.screen():find("Find file from " .. revision, 1, true) end, "the file prompt")
  t.type "sub"
  g.selected("sub")
  t.keys "RET"
end
for _, revision in ipairs({ "main", "{index}" }) do
  find_file(revision)
  in_folder(revision)
end

local entry = "160000 " .. old
local listing = t.file("sides", ("0 %s\tsub\n%s 1\tsub\n160000 %s 2\tsub\n160000 %s 3\tsub\n"):format(
  ("0"):rep(#old), entry, staged, new))
local sides = t.proc.run("sh", "-c", [[git -C "$1" update-index --index-info < "$2"]],
  "sh", g.dir, listing)
t.eq(sides.code, 0, sides.stderr)
local function refused(message)
  g.wait(function() return (t.echo() or ""):find(message, 1, true) end, message .. ", not " .. (t.echo() or ""))
end
find_file("{index}")
refused("sub has a conflict")
t.eq(current(), "README")
g.git("update-index", "--force-remove", "sub")
g.git("update-index", "--add", "--cacheinfo", "160000," .. staged .. ",sub")

assert(os.rename(sub, g.dir .. "/../moved"))
t.open(g.dir .. "/README")
status()
g.point("super", "-Subproject commit " .. old)
t.keys "RET"
refused("sub is not a file in " .. g.git("rev-parse", "--short=7", "HEAD"))
find_file("{index}")
refused("sub is not a file in the index")
