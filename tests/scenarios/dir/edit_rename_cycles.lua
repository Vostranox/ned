-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox

-- A single name edit can swap files while preserving their marks and updating permissions and links.

local t = ned.test
t.area_keys()

local first = t.file("tree/a", "A\n")
local dir = first:match("^(.*)/a$")
t.file("tree/b", "B\n")
t.file("tree/c", "C\n")
t.file("tree/d", "D\n")
t.file("tree/gone", "G\n")
t.file("tree/moved", "M\n")
local windows = t.lua [[ return ned.os ]] == "windows"
local long_a, long_b = ("a"):rep(250), ("山"):rep(83)
if not windows then
  t.file("tree/" .. long_a, "long A")
  t.file("tree/" .. long_b, "long B")
end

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

t.lua(([[ ned.dir.open(%q) ]]):format(dir))
t.settle()

goto_name "c"
t.keys "m"

t.keys "M-a"
t.lua [[
  local b = ned.view.current().buffer
  local renames = { a = "b", b = "a", c = "d", d = "e", gone = "", moved = "new/dir/moved" }
  if ned.os ~= "windows" then
    local a, b = ("a"):rep(250), ("山"):rep(83)
    renames[a], renames[b] = b, a
  end
  local text = b:text(0, b:len())
  local edits = {}
  for name, new in pairs(renames) do
    local at = text:find(" " .. name .. "\n", 1, true)
    edits[#edits + 1] = { at, at + #name, new }
  end
  table.sort(edits, function(x, y) return x[1] > y[1] end)
  for _, e in ipairs(edits) do
    b:replace(e[1], e[2], e[3])
  end
]]
t.keys "C-c C-c"
t.settle()

local function read(name)
  local r = t.proc.run("cat", dir .. "/" .. name)
  return r.code == 0 and r.stdout or nil
end
t.eq(read "a", "B\n", "a holds b's content")
t.eq(read "b", "A\n", "b holds a's content")
if not windows then
  t.eq(read(long_a), "long B", "a swap does not need extra room in either name")
  t.eq(read(long_b), "long A")
end
t.eq(read "c", nil, "c moved away")
t.eq(read "d", "C\n", "c is d now")
t.eq(read "e", "D\n", "d is e now")
t.eq(read "gone", "G\n", "an emptied name deletes nothing")
t.eq(read "new/dir/moved", "M\n", "a name with a / moves the file, making its directories")
t.expect_messages("Circular renaming: using temporary file name")

local text = t.lua [[ local b = ned.view.current().buffer return b:text(0, b:len()) ]]
t.ok(text:find("\nD [^\n]* gone\n"), "gone is flagged for deletion: " .. text)
t.ok(text:find("\n%* [^\n]* d\n"), "the mark followed c to d")
t.ok(text:find(" new\n", 1, true), "the new directory shows")
t.ok(not text:find("wdired", 1, true), "no temporary name is left")
local head = t.lua [[
  local v = ned.view.current()
  local text = v.buffer:text(0, v.buffer:len())
  local head = v:selections()[1].head
  return text:sub(head + 1, text:find("\n", head + 1, true) - 1)
]]
t.eq(head, "e", "point stayed on its file, d renamed to e")

t.symlink("b", dir .. "/link")
t.keys "g"
t.keys "M-a"
t.lua [[
  local b = ned.view.current().buffer
  local text = b:text(0, b:len())
  local function line_of(name)
    local stop = text:find(" " .. name .. "\n", 1, true)
    local start = stop
    while start > 0 and text:sub(start, start) ~= "\n" do start = start - 1 end
    return start, stop
  end
  -- The link's target first: it lies after the permissions. `find` counts from 1, positions from 0.
  local at = text:find(" link %-> b\n") - 1 + #" link -> "
  b:replace(at, at + 1, "a")
  local start = line_of("e")
  -- The line is the mark, a space, then the type letter: the permissions follow it, read-only text that
  -- is typed over a place at a time.
  ned.view.current():set_selections({ start + 3 })
]]
if not windows then
  t.keys "r w x - - - - - -"
end
t.keys "C-c C-c"
t.settle()
if not windows then
  t.eq(t.stat(dir .. "/e").mode, "700", "e's permissions changed")
end
t.eq(t.readlink(dir .. "/link"), "a", "the link points at a")

t.keys "M-a"
t.file("tree/later", "visible")
t.lua [[
  refreshed = nil
  ned.spawn(function()
    local b = ned.view.current().buffer
    ned.dir.refresh(b)
    refreshed = b:text():find(" later\n", 1, true) ~= nil
  end)
]]
t.settle()
t.eq(t.lua "return refreshed == nil", true)
t.keys "C-c C-c"
t.settle()
t.eq(t.lua "return refreshed", true)
