-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox

-- Yanking marked files into a second listing copies them or creates links.

local t = ned.test
t.area_keys()

local function on_screen(s)
  return t.screen():gsub("\n", ""):find(s, 1, true) ~= nil
end

local first = t.file("from/one.txt", "1\n")
local from = first:match("^(.*)/one%.txt$")
t.file("from/two.txt", "2\n")
local to = t.file("to/keep.txt", "k\n"):match("^(.*)/keep%.txt$")

local function text()
  return t.lua [[ local b = ned.view.current().buffer return b:text(0, b:len()) ]]
end

local function goto_name(name)
  local s = text()
  local from = 1
  while true do
    local at = s:find(" " .. name .. "\n", from, true)
    assert(at, "no line of " .. name)
    if s:sub(at - 1, at - 1):match("%d") then
      t.lua(("ned.view.current():set_selections({ %d })"):format(at))
      return
    end
    from = at + 1
  end
end

t.lua(([[ ned.dir.open(%q) ]]):format(from))
t.settle()
goto_name "one.txt"
t.keys "m m"
t.eq(#t.lua "return ned.dir.marked()", 2, "both files marked")

t.lua(([[ ned.dir.open(%q) ]]):format(to))
t.settle()
t.keys "y"
t.ok(t.screen():find("Copy here", 1, true), "the yank menu shows")
local menu = t.buffer("menu") or "<no menu>"
t.ok(menu:find("^Yank marked files\n\nSelect yank operation on marked files\nc  Copy here\n"), menu)
t.ok(not menu:find("directory", 1, true), menu)
t.keys "c"
t.settle()

local function read(path)
  local r = t.proc.run("cat", path)
  return r.code == 0 and r.stdout or nil
end
t.eq(read(to .. "/one.txt"), "1\n", "one.txt copied")
t.eq(read(to .. "/two.txt"), "2\n", "two.txt copied")
t.eq(read(from .. "/one.txt"), "1\n", "the source stays")
local copied = text()
t.ok(copied:find(" one%.txt\n") and copied:find(" two%.txt\n"), "the target listing shows the copies")
t.expect_echo("Copied 2 files")
t.lua [[ ned.spawn(function() ned.command.run("dir.ops_log") end) ]]
t.settle()
t.ok(t.buffer("Directory operations"):find("Copy 2 files into " .. to .. ": Copied 2 files", 1, true),
  "the log: " .. t.buffer("Directory operations"))

local dest = t.file("dest/here", ""):match("^(.*)/here$")
for _, source in ipairs { { from, "two.txt" }, { to, "keep.txt" } } do
  t.lua(("ned.dir.open(%q)"):format(source[1]))
  t.settle()
  goto_name(source[2])
  t.keys "m"
end
t.lua(("ned.dir.open(%q)"):format(dest))
t.settle()
t.keys "y r"
t.settle()
local log = t.buffer("Directory operations")
t.ok(log:find("Move 2 files from " .. from .. ", " .. to .. " into " .. dest, 1, true), log)
t.ok(log:find(from .. "/two.txt", 1, true) and log:find(to .. "/keep.txt", 1, true), log)

t.lua(([[ ned.dir.open(%q) ]]):format(from))
t.settle()
t.eq(#t.lua "return ned.dir.marked()", 0, "the yank unmarked its files")
goto_name "one.txt"
t.keys "m"
t.lua(([[ ned.dir.open(%q) ]]):format(to))
t.settle()
if t.windows then
  t.lua [[
    ned.keymap.set("dir", "H", false)
    ned.keymap.set("dir", "<f8>", "dir.hardlink")
  ]]
end
t.keys "y s"
t.ok(on_screen("Overwrite 'one.txt'?"), "the copy is in the way: " .. t.screen())
t.keys "y"
t.settle()
local refused = t.windows and (t.echo() or ""):find("Developer Mode", 1, true)
if refused then
  t.expect_echo_match("Settings > System > For developers.-hard link to a file %(<f8>%) needs neither")
  t.eq(read(to .. "/one.txt"), "1\n", "a refused link preserves the copy")
else
  t.eq(t.readlink(to .. "/one.txt"), from .. "/one.txt", "one.txt is a link to its source now")
end
t.lua(([[ ned.dir.open(%q) ]]):format(from))
t.settle()
t.eq(#t.lua "return ned.dir.marked()", refused and 1 or 0, "only a successful yank unmarks its file")

if not t.windows then
  for _, operation in ipairs({ { "y", "relative" }, { "h", "hard" } }) do
    local dst = t.file(operation[2] .. "/keep.txt", ""):match("^(.*)/keep%.txt$")
    goto_name "one.txt"
    t.keys "m"
    t.lua(([[ ned.dir.open(%q) ]]):format(dst))
    t.settle()
    t.keys("y " .. operation[1])
    t.settle()
    local link = dst .. "/one.txt"
    t.eq(read(link), "1\n", operation[2])
    if operation[1] == "y" then
      t.eq(t.readlink(link), "../from/one.txt", "the target is relative to the destination")
    else
      t.eq(t.proc.run("test", link, "-ef", from .. "/one.txt").code, 0, "the same inode")
      t.eq(t.proc.run("test", "-L", link).code, 1, "a hard link")
    end
    t.lua(([[ ned.dir.open(%q) ]]):format(from))
    t.settle()
    t.eq(#t.lua "return ned.dir.marked()", 0)
  end
end

t.file("from/folder/child.txt", "through the link\n")
if refused then t.file("from/other/child.txt", "other child\n") end
t.file("from/existing", "keep me\n")
t.keys "C-x 1 U g"
t.settle()

local function link_folder(key, name)
  goto_name "folder"
  t.keys(key)
  t.type(name)
  t.keys "RET"
  t.settle()
end

local function expect_offer()
  local prompt = t.buffer("Minibuf-1") or ""
  t.ok(prompt:find("Make a junction instead", 1, true) and prompt:find("on this machine", 1, true)
    and prompt:find("(y or n)", 1, true), "junction confirmation: " .. prompt)
  return prompt
end

local name = "folder-link"
link_folder("S", name)
if refused then
  expect_offer()
  t.keys "C-g"
  t.settle()
  t.expect_echo("Symlinked 0 files, stopped")
  t.ok(not text():find(name, 1, true), "stopping creates no link")

  link_folder("Y", "existing")
  t.ok(on_screen("Overwrite 'existing'?"), t.screen())
  t.keys "y"
  t.settle()
  expect_offer()
  t.keys "n"
  t.settle()
  t.expect_echo("Symlinked 0 files, 1 skipped")
  t.eq(read(from .. "/existing"), "keep me\n", "declining keeps the existing destination")

  link_folder("S", name)
  expect_offer()
  t.keys "y"
  t.settle()
  t.expect_echo("Created 1 junction")
else
  t.expect_echo("Symlinked 1 file")
end

local link = from .. "/" .. name
if t.windows then
  local script = ("(Get-Item -LiteralPath '%s' -Force).LinkType"):format(link:gsub("'", "''"))
  local kind = t.proc.run("powershell.exe", "-NoProfile", "-NonInteractive", "-Command", script)
  t.eq(kind.code, 0, kind.stderr)
  t.eq(kind.stdout:match("%S+"), refused and "Junction" or "SymbolicLink", "the link type on disk")
end
t.eq(read(link .. "/child.txt"), "through the link\n", "the link reaches the selected folder")
t.ok(text():match("\n. l[^\n]* folder%-link %-> "), "the refreshed listing shows a link: " .. text())

if not refused then
  link_folder("Y", "relative-folder")
  t.expect_echo("Symlinked 1 file")
  t.eq(t.readlink(from .. "/relative-folder"), "folder", "the relative link stores a relative target")
  t.eq(read(from .. "/relative-folder/child.txt"), "through the link\n")
else
  for _, source in ipairs({ "folder", "other" }) do
    goto_name(source)
    t.keys "m"
  end
  t.lua(([[ ned.dir.open(%q) ]]):format(to))
  t.settle()
  t.keys "y s"
  for _ = 1, 2 do
    t.settle()
    local prompt = expect_offer()
    t.keys(prompt:find("folder: Make a junction", 1, true) and "y" or "n")
  end
  t.settle()
  t.expect_echo("Created 1 junction, 1 skipped")
  t.eq(read(to .. "/folder/child.txt"), "through the link\n")
  t.ok(not text():find(" other", 1, true), "the declined folder is absent")
  t.lua(([[ ned.dir.open(%q) ]]):format(from))
  t.settle()
  t.eq(table.concat(t.lua "return ned.dir.marked()", " "), from .. "/other", "the declined source stays marked")
end
