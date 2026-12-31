-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Dired skips named pipes during search and refuses to replace a file with a link to itself.
-- ext: proc

local t = ned.test
t.area_keys()
t.lua [[ ned.opt.prompt.inline_max_lines = 3 ]]

local a = t.file("ls/a.txt", "one needle\n")
local dir = a:match("^(.*)/a%.txt$")
t.file("ls/b.txt", "b\n")
t.file("ls/c.txt", "nothing\n")
t.file("ls/#auto#", "x\n")
t.file("ls/pkg/inner.txt", "inner\n")
t.eq(t.proc.run("sh", "-c", ("printf x | gzip > %q"):format(dir .. "/c.txt.gz")).code, 0)
t.eq(t.proc.fixture(t.tar(), "-czf", dir .. "/pkg.tar.gz", "-C", dir, "pkg").code, 0)
t.eq(t.proc.run("rm", "-r", dir .. "/pkg").code, 0)
if t.windows then
  -- Windows lacks filesystem FIFOs.
  t.file("ls/pipe", "")
else
  t.eq(t.proc.run("mkfifo", dir .. "/pipe").code, 0)
end

local listing = t.lua(([[ return ned.dir.open(%q).name ]]):format(dir))
t.settle()

local function text()
  return t.buffer(listing) or ""
end

local function line_of(name)
  for line in text():gmatch("[^\n]+") do
    if line:sub(-#name - 1) == " " .. name then
      return line
    end
  end
end

local function goto_name(name)
  local at = text():find(" " .. name .. "\n", 1, true)
  assert(at, "no line of " .. name .. "\n" .. text())
  t.lua(("ned.view.current():set_selections({ %d })"):format(at + 1))
end

local function marked(name)
  local line = line_of(name)
  return line ~= nil and line:sub(1, 1) == "*"
end

local function wait_for(ready, what)
  for _ = 1, 500 do
    t.settle()
    if ready() then
      return
    end
    t.proc.run("sleep", "0.02")
  end
  error("timed out waiting for " .. what .. "\n" .. t.screen())
end

local function said(message)
  wait_for(function()
    return (t.buffer "Messages" or ""):find(message, 1, true) ~= nil
  end, message)
end

local function contents(name)
  return t.proc.run("cat", dir .. "/" .. name).stdout
end

local function exists(name)
  return t.proc.run("test", "-e", dir .. "/" .. name).code == 0
end

goto_name "a.txt"
t.keys "S"
t.ok((t.buffer("Minibuf-1") or ""):find("^Symlink a.txt from: ") and t.screen():find("Symlink a.txt", 1, true), t.screen())
t.keys "RET"
said "Symlinked 0 files, 1 skipped"
t.ok(t.proc.run("test", "-L", a).code ~= 0, "a.txt is no link")
t.eq(contents "a.txt", "one needle\n", "a.txt keeps its text")
goto_name "a.txt"
t.keys "H"
t.keys "RET"
said "Hardlinked 0 files, 1 skipped"
t.eq(contents "a.txt", "one needle\n", "a.txt is still there")

-- Opening the pipe would block until a writer arrived.
t.keys "% g"
t.ok(t.screen():find("Mark files containing (regexp)", 1, true), t.screen())
t.type "needle"
t.keys "RET"
said "1 file marked"
t.ok(marked "a.txt" and not marked "c.txt", text())

t.keys "U"
t.keys "* c"
t.keys "SPC"
t.keys "*"
t.settle()
t.ok(marked "a.txt" and marked "b.txt" and marked "c.txt" and marked "pipe", text())
t.keys "U"

goto_name "#auto#"
t.keys "m"
t.keys "C-x M-o"
t.settle()
t.ok(line_of "#auto#" == nil, "omitted\n" .. text())
goto_name "b.txt"
t.keys "m"
t.keys "D"
t.ok(t.screen():find("Delete b.txt?", 1, true), "only the shown mark counts\n" .. t.screen())
t.keys "y"
wait_for(function()
  return not exists "b.txt"
end, "b.txt deleted")
t.ok(exists "#auto#", "the hidden file stays")
t.keys "C-x M-o"
t.keys "U"

t.lua [[ ned.opt.dir.delete_by_moving_to_trash = true ]]
goto_name "c.txt"
t.keys "C-u D"
t.ok(t.screen():find("Trash c.txt?", 1, true), t.screen())
t.keys "n"
t.lua [[ ned.opt.dir.delete_by_moving_to_trash = false ]]

goto_name "c.txt"
t.keys "Z"
-- A long temporary path can wrap the question across rows.
t.ok(t.screen():gsub("\n", ""):find("already exists.  Really compress?", 1, true), t.screen())
t.keys "n"
t.settle()
t.ok(exists "c.txt", "not compressed")
t.eq(t.proc.run("sh", "-c", ("gzip -dc %q"):format(dir .. "/c.txt.gz")).stdout, "x", "the .gz kept")

goto_name "a.txt"
t.keys "% R"
t.type "\\.txt$"
t.keys "RET"
t.type ".md"
t.keys "RET"
t.ok(t.screen():find("Rename 'a.txt' to 'a.md'?", 1, true), t.screen())
t.keys "y"
wait_for(function()
  return exists "a.md" and not exists "a.txt"
end, "a.md")

goto_name "c.txt"
t.keys "c"
t.ok(t.screen():find("Compress to", 1, true), t.screen())
t.type "out.tar.gz"
t.keys "RET"
wait_for(function()
  return exists "out.tar.gz"
end, "out.tar.gz")
t.ok(t.proc.run(t.tar(), "-tzf", dir .. "/out.tar.gz").stdout:find("c.txt", 1, true))

goto_name "pkg.tar.gz"
t.keys "!"
t.ok(t.screen():find("default tar xf", 1, true), t.screen())
t.keys "RET"
wait_for(function()
  return exists "pkg/inner.txt"
end, "the archive extracted")

t.keys "g"
wait_for(function()
  return line_of "pkg" ~= nil
end, "the listing shows pkg")
goto_name "pkg"
t.keys "M-x"
t.type "dir.insert_subdir"
t.keys "RET"
wait_for(function()
  return text():find("inner.txt", 1, true) ~= nil
end, "pkg's entries under its line")
t.keys "$"
wait_for(function()
  return text():find("inner.txt", 1, true) == nil
end, "pkg's entries hidden")
