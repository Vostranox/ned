-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox

-- Visiting a directory opens its listing and holds subsequent keys until the listing is ready.

local t = ned.test
t.area_keys()

local sub = t.file("proj/sub/inside.txt", "inside\n"):match("^(.*)/inside%.txt$")
local proj = sub:match("^(.*)/sub$")
t.file("proj/sub/zeta.txt", "z\n")
t.file("proj/top.txt", "top\n")
t.file("proj/.project", "")
t.file("proj/locked/hidden.txt", "h\n")
local other = t.file("proj/other/o.txt", "o\n"):match("^(.*)/o%.txt$")
t.proc.run("ln", "-s", sub, proj .. "/link")

local function run(command)
  t.lua(([[ ned.spawn(function() ned.command.run(%q) end) ]]):format(command))
  t.settle()
end

local function run_with(path)
  t.lua(([[ ned.spawn(function() ned.command.run("file.find", { %q }) end) ]]):format(path))
  t.settle()
end

local function find(typed, key)
  t.keys "C-x C-f"
  t.type(typed)
  t.keys(key or "RET")
  t.settle()
end

local function current(field)
  return t.lua(("return ned.view.current().buffer.%s"):format(field))
end

local function buffers()
  return t.lua "return #ned.buffer.list()"
end

local function scratch()
  t.lua [[ ned.view.current():set_buffer(ned.buffer.get("scratch")) ]]
end

local function name_at_point()
  return t.lua [[
    local v = ned.view.current()
    local text = v.buffer:text(0, v.buffer:len())
    local head = v:selections()[1].head
    local stop = text:find("\n", head + 1, true)
    return text:sub(head + 1, stop - 1)
  ]]
end

local function goto_name(name)
  local text = t.lua [[ local b = ned.view.current().buffer return b:text(0, b:len()) ]]
  local at = text:find(" " .. name .. "\n", 1, true)
  t.ok(at, "no line of " .. name .. " in " .. text)
  t.lua(("ned.view.current():set_selections({ %d })"):format(at))
end

find "proj/sub/"
t.eq(current "mode", "dir", "a directory lists in a dir buffer")
t.eq(current "dir", sub, "the directory typed")
t.eq(name_at_point(), "inside.txt", "point on the first file")
local listing = current "id"
local count = buffers()
goto_name "zeta.txt"

scratch()
find("proj/sub", "M-RET")
t.eq(current "id", listing, "the listing of the directory is reused")
t.eq(buffers(), count, "no buffer is made")
t.eq(name_at_point(), "zeta.txt", "point stays where it was")

scratch()
find "proj/su"
t.eq(current "id", listing, "the candidate's directory lists")

t.file("proj/ahead/a.txt", "a\n")
t.file("proj/ahead/b.txt", "b\n")
scratch()
t.keys "C-x C-f"
t.type "proj/ahead/"
t.keys "RET C-n"
t.settle()
t.eq(name_at_point(), "b.txt", "C-n moved down from the first file")

scratch()
find "proj/top.txt"
t.eq(current "name", "top.txt")
t.keys "C-x C-f M-RET"
t.settle()
t.eq(current "dir", proj, "the prompt's directory, the file's")
t.eq(name_at_point(), "top.txt", "point on the file the window showed")
local proj_listing = current "id"

-- A dot also matches filenames. Give the picker time to select a match
-- before accepting the literal directory component.
for suffix, expected in pairs { ["."] = listing, [".."] = proj_listing } do
  scratch()
  t.keys "C-x C-f"
  t.type("proj/sub/" .. suffix)
  t.settle()
  t.keys "RET"
  t.settle()
  t.eq(current "id", expected, "the typed directory wins for " .. suffix)
end

scratch()
find "proj/sub/inside.txt"
t.eq(current "name", "inside.txt")
run "file.find_root"
t.eq(current "id", proj_listing, "the root's listing")
t.eq(name_at_point(), "top.txt", "a listing that existed keeps its point")

scratch()
find "proj/link/"
t.eq(current "mode", "dir")
t.eq(current "dir", proj .. "/link", "the link's own name")
t.ok(current "id" ~= listing, "a listing of its own")
t.ok(t.lua [[ local b = ned.view.current().buffer return b:text(0, b:len()) ]]:find(" inside.txt\n", 1, true))

scratch()
t.lua(([[ ned.spawn(function() visited = ned.buffer.visit(%q) end) ]]):format(other))
t.settle()
t.eq(t.lua "return visited.mode", "dir", "find-file-noselect lists the directory")
t.eq(t.lua "return visited.dir", other)
t.eq(current "name", "scratch", "no window shows it")
t.lua [[ ned.view.current():set_buffer(visited) ]]
t.eq(name_at_point(), "o.txt", "point on its first file")

-- Root can read mode-000 directories. Restore permissions before any assertion can fail.
t.proc.run("chmod", "000", proj .. "/locked")
local checked, failure = pcall(function()
  if t.proc.run("ls", proj .. "/locked").code ~= 0 then
    scratch()
    count = buffers()
    find("proj/locked/", "M-RET")
    t.expect_echo_match "Permission denied"
    t.eq(current "name", "scratch", "the window shows its buffer again")
    t.eq(buffers(), count, "no listing is left")
  end
end)
t.proc.run("chmod", "755", proj .. "/locked")
assert(checked, failure)

scratch()
find "proj/new.txt"
t.eq(current "name", "new.txt")
t.ok(current "mode" ~= "dir", "a file buffer")
t.expect_echo "(New file)"

scratch()
find("proj/later", "M-RET")
t.eq(current "name", "later", "a new file's buffer")
t.file("proj/later/l.txt", "l\n")
scratch()
find "proj/later/"
t.eq(current "mode", "dir", "the directory lists, not the new file's buffer")
t.eq(current "dir", proj .. "/later")
t.file("proj/was_file", "content\n")
scratch()
find("proj/was_file", "M-RET")
t.eq(current "name", "was_file", "the file's buffer")
t.proc.run("rm", proj .. "/was_file")
t.file("proj/was_file/inner.txt", "i\n")
scratch()
find "proj/was_file/"
t.eq(current "mode", "dir", "the directory lists, not the file's old buffer")
t.eq(current "dir", proj .. "/was_file")

local home = os.getenv("HOME")
local project = proj:match("^(.*)/proj$")
local in_home = home and proj:sub(1, #home + 1) == home .. "/"
if home and home:find("/target/iso/", 1, true) then
  t.ok(in_home, "the fixture " .. proj .. " lies in the runner's home " .. home)
end
if in_home then
  local tilde = "~" .. proj:sub(#home + 1)
  scratch()
  t.lua(([[ ned.spawn(function() from_home = ned.buffer.visit(%q) end) ]]):format(tilde .. "/sub/"))
  t.settle()
  t.eq(t.lua "return from_home.id", listing, "`~/…/sub/` is sub's listing")
  run_with(tilde .. "/other/")
  t.eq(current "mode", "dir")
  t.eq(current "dir", other, "`file.find` of `~/…/other/` lists it")
  for _, dir in ipairs { project, proj } do
    t.ok(t.proc.run("test", "-e", dir .. "/~").code ~= 0, "no `~` directory in " .. dir)
  end
end
