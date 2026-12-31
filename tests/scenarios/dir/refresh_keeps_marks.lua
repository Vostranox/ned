-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Refreshing a listing preserves marks and each window's position.

local t = ned.test
t.area_keys()

local first = t.file("tree/a.txt", "")
local dir = first:match("^(.*)/a%.txt$")
t.file("tree/b.txt", "")
t.file("tree/c.txt", "")
t.file("tree/d/x", "")

t.lua(([[ ned.dir.open(%q) ]]):format(dir))
t.settle()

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

local function name_at_point()
  return t.lua [[
    local v = ned.view.current()
    local text = v.buffer:text(0, v.buffer:len())
    local head = v:selections()[1].head
    local stop = text:find("\n", head + 1, true)
    return text:sub(head + 1, stop - 1)
  ]]
end

local function marked()
  local list = t.lua "return ned.dir.marked()"
  local names = {}
  for _, path in ipairs(list) do
    names[#names + 1] = path:sub(#dir + 2)
  end
  return table.concat(names, " ")
end

goto_name "b.txt"
t.keys "m"
t.eq(marked(), "b.txt", "m marked b.txt")
t.eq(name_at_point(), "c.txt", "and point moved to the next file")
t.ok(text():find("\n%* [^\n]* b%.txt\n"), "the mark shows in column 0")

t.file("tree/aa.txt", "")
t.proc.run("rm", dir .. "/a.txt")
t.ok(t.ext("watch", "wait_idle"), "the hub saw the changes")
t.settle()
t.ok(text():find(" aa%.txt\n"), "the new file shows")
t.ok(not text():find(" a%.txt\n"), "the removed one is gone")
t.eq(marked(), "b.txt", "the mark stayed")
t.ok(text():find("\n%* [^\n]* b%.txt\n"), "and still shows")
t.eq(name_at_point(), "c.txt", "point stayed on its file")

t.keys "g"
t.eq(marked(), "b.txt")
t.eq(name_at_point(), "c.txt")

t.lua "listing = ned.view.current().buffer"
for _, back in ipairs {
  { name = "ab.txt", size = 0, by = "ned.view.current():set_buffer(listing)" },
  { name = "ac.txt", size = 0, by = "ned.command.run('buffer.previous')" },
  { name = "ad.txt", size = 0, by = "ned.opt.buffers.cycle_skip = 'never' ned.command.run('window.quit')" },
  { name = "ae.txt", size = 123456, by = "ned.view.current():set_buffer(listing)" },
} do
  goto_name(back.name == "ab.txt" and "aa.txt" or "ab.txt")
  t.keys "m"
  goto_name "c.txt"
  t.lua [[ ned.view.current():set_buffer(ned.buffer.get("scratch")) ]]
  t.settle()
  t.file("tree/" .. back.name, ("x"):rep(back.size))
  t.ok(t.ext("watch", "wait_idle"), "the hub saw the change")
  t.settle()
  t.ok(
    t.lua "return listing:text(0, listing:len())":find(" " .. back.name .. "\n", 1, true),
    "the hidden listing was refreshed with " .. back.name
  )
  t.lua(("ned.spawn(function() %s end)"):format(back.by))
  t.settle()
  t.eq(t.lua "return ned.view.current().buffer == listing", true, back.by)
  t.eq(name_at_point(), "c.txt", "its point stayed on its file, after " .. back.by)
  t.keys "U"
end
goto_name "c.txt"
t.lua [[
  first = ned.view.current()
  first:set_buffer(ned.buffer.get("scratch"))
]]
t.settle()
t.lua "second = first:split() second:select() second:set_buffer(listing)"
t.settle()
goto_name "ab.txt"
t.lua [[ second:set_buffer(ned.buffer.get("scratch")) ]]
t.settle()
t.file("tree/af.txt", ("x"):rep(1234567))
t.ok(t.ext("watch", "wait_idle"), "the hub saw the change")
t.settle()
for window, name in pairs { first = "c.txt", second = "ab.txt" } do
  t.lua(window .. ":select() ned.spawn(function() ned.command.run('buffer.previous') end)")
  t.settle()
  t.eq(t.lua "return ned.view.current().buffer == listing", true, window)
  t.eq(name_at_point(), name, "the " .. window .. " window is back on its own file")
end
t.lua "first:select()"
t.keys "C-x 1"
t.settle()
goto_name "b.txt"
t.keys "m"

t.keys "t"
t.eq(marked(), "d aa.txt ab.txt ac.txt ad.txt ae.txt af.txt c.txt", "t toggled")
t.keys "U"
t.eq(marked(), "", "U unmarked all")
t.keys "* /"
t.eq(marked(), "d", "* / marked the directory")
goto_name "d"
t.keys "u"
t.eq(marked(), "", "u unmarked it")

-- A watch can report a replacement as a write to the same name.
local path = dir .. "/c.txt"
goto_name "c.txt"
t.keys "d"
t.ok(text():find("\nD [^\n]* c%.txt\n"), "the first file is flagged")
assert(os.rename(path, dir .. "/../old-c.txt"))
t.file("tree/c.txt", "")
t.ext("watch", "inject", path, "modified")
t.ok(t.ext("watch", "wait_idle"))
t.settle()
t.ok(text():find("\n  [^\n]* c%.txt\n"), "the replacement has no flag")
t.keys "x"
t.expect_echo("(No deletions requested)")
