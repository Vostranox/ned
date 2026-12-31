-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Buffers and listings follow renames. Directory searches use the marked roots.

local t = ned.test
t.area_keys()

local function text()
  return t.lua [[ local b = ned.view.current().buffer return b:text(0, b:len()) ]]
end

local function goto_name(name)
  local s = text()
  local from = 1
  while true do
    local at = s:find(" " .. name .. "\n", from, true)
    assert(at, "no line of " .. name .. " in " .. s)
    if s:sub(at - 1, at - 1):match("%d") then
      t.lua(("ned.view.current():set_selections({ %d })"):format(at))
      return
    end
    from = at + 1
  end
end

local function read(path)
  local r = t.proc.run("cat", path)
  return r.code == 0 and r.stdout or nil
end

local function rename(name, to, dir)
  goto_name(name)
  t.keys "R"
  t.keys(string.rep("DEL ", #(dir .. "/")))
  t.type(dir .. "/" .. to)
  t.keys "M-RET"
  t.settle()
end

local f = t.file("fol/f.txt", "f\n")
local dir = f:match("^(.*)/f%.txt$")
t.file("fol/d/inside.txt", "i\n")
t.file("fol/README", "")
t.file("fol/readme.md", "")
t.file("fol/src.d/x", "")

t.open "fol/f.txt"
t.settle()
t.lua(([[ ned.dir.open(%q) ]]):format(dir))
t.settle()
rename("f.txt", "g.txt", dir)
local visiting = t.lua(([[
  for _, b in ipairs(ned.buffer.list()) do
    if b.path == %q then return b.name end
  end
]]):format(dir .. "/g.txt"))
t.eq(visiting, "g.txt", "the file's buffer follows it")

t.lua(([[ ned.dir.open(%q) ]]):format(dir .. "/d"))
t.settle()
t.lua(([[ ned.dir.open(%q) ]]):format(dir))
t.settle()
rename("d", "e", dir)
local moved = t.lua(([[
  for _, b in ipairs(ned.buffer.list()) do
    if b.mode == "dir" and b.dir == %q then return b:text(0, b:len()) end
  end
]]):format(dir .. "/e"))
t.ok(moved and moved:find(" inside%.txt\n"), "d's listing lists e now: " .. tostring(moved))

t.keys "/"
t.type "read"
t.keys "RET"
t.settle()
t.ok(not text():find(" g%.txt\n"), "narrowed: " .. text())
t.keys "g"
t.settle()
t.ok(text():find(" g%.txt\n"), "g lists everything again: " .. text())

t.keys "% m"
t.type "^readme"
t.keys "RET"
t.settle()
t.expect_echo("2 matching files marked")
t.eq(#t.lua "return ned.dir.marked()", 2, "README and readme.md")
t.keys "U"
t.keys "* /"
t.settle()
t.expect_echo("2 directory files marked")
t.keys "U"

goto_name "e"
t.keys "m"
t.keys "."
t.ok(t.screen():find("\nFd", 1, true) and not t.screen():find("Fd in", 1, true),
  "only the query is asked: " .. t.screen())
t.type "inside"
t.keys "RET"
t.settle()
t.ok(text():find(" inside%.txt\n"), "e searched: " .. text())

t.lua(([[ ned.dir.open(%q) ]]):format(dir))
t.settle()
t.keys "U"
goto_name "src.d"
t.keys "C-,"
t.settle()
t.eq(read(dir .. "/src_copy.d/x"), "", "src.d's copy is src_copy.d")
t.expect_echo("Duplicated 1 item(s).")
