-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Dot entries are optional in listings and always excluded from marking and renaming.

local t = ned.test
t.area_keys()
t.lua [[ ned.opt.dir.reuse_buffer = true ]]

local dir = t.file("dots/a.txt", "a\n"):match("^(.*)/a%.txt$")
t.file("dots/b.md", "b\n")
t.file("dots/sub/inner.txt", "inner\n")
t.proc.run("mkdir", dir .. "/empty")
for i, name in ipairs { "empty", "a.txt", "sub", "b.md" } do
  t.proc.run("touch", "-t", ("200%d01010000"):format(i), dir .. "/" .. name)
end

local function text()
  return t.lua [[ local b = ned.window.current().buffer return b:text(0, b:len()) ]]
end

local function names()
  return t.lua [[
    local b = ned.window.current().buffer
    local out = {}
    for _, e in ipairs(ned.dir.entries(b, 1, b:line_count())) do out[#out + 1] = e.name end
    return table.concat(out, " ")
  ]]
end

local function marked()
  return t.lua [[
    local b = ned.window.current().buffer
    local out = {}
    for _, e in ipairs(ned.dir.entries(b, 1, b:line_count())) do
      if b:line(e.line):sub(1, 1) == "*" then out[#out + 1] = e.name end
    end
    return table.concat(out, " ")
  ]]
end

local function goto_entry(name)
  t.lua(([[
    local b = ned.window.current().buffer
    for _, e in ipairs(ned.dir.entries(b, 1, b:line_count())) do
      if e.name == %q then ned.window.current():set_selections({ e.start + #b:line(e.line) - #e.name }) end
    end
  ]]):format(name))
  t.settle()
end

local function at()
  return t.lua [[
    local b = ned.window.current().buffer
    local e = ned.dir.entry_at(b, ned.window.current():selections()[1].head)
    return e and e.name
  ]]
end


local function keys(k)
  t.keys(k)
  t.settle()
end

local function set_dots(on)
  t.lua(("ned.option.set('dir.dot_entries', %s)"):format(tostring(on)))
  keys "g"
end

local function expect_listing(dots)
  t.expect_eza(text(), dir, dots, dots and "the listing is eza -aalg's" or "the listing is eza -alg's")
end

t.eq(t.lua [[ return ned.option.get("dir.dot_entries") ]], false, "off by default")
t.lua(([[ ned.dir.open(%q) ]]):format(dir))
t.settle()

expect_listing(false)
t.eq(names(), "empty sub a.txt b.md", "no . and ..")
t.eq(at(), "empty", "point starts on the first entry")

keys "* /"
t.eq(marked(), "empty sub", "* / marks the directories")
keys "t"
t.eq(marked(), "a.txt b.md", "t toggles the marks")
keys "U"
t.eq(marked(), "", "U unmarks them all")

goto_entry "a.txt"
keys "s"
t.expect_echo "Sorted by date"
t.eq(names(), "b.md sub a.txt empty", "by date")
t.eq(at(), "b.md", "point on the newest")
goto_entry "a.txt"
keys "s"
t.expect_echo "Sorted by name"
t.eq(names(), "empty sub a.txt b.md", "by name")
t.eq(at(), "a.txt", "point keeps its entry")

t.lua [[ ned.opt.dir.date_sort_to_newest = false ]]
keys "s"
t.eq(names(), "b.md sub a.txt empty", "by date")
t.eq(at(), "a.txt", "point keeps its entry with dir.date_sort_to_newest off")
keys "s"
t.lua [[ ned.opt.dir.date_sort_to_newest = true ]]

goto_entry "sub"
keys "i"
t.eq(names(), "inner.txt", "sub's entries")
t.eq(at(), "inner.txt", "point on sub's first entry")
keys "^"
t.eq(at(), "sub", "^ goes up, point on sub")

goto_entry "empty"
keys "i"
t.eq(text(), "  " .. dir .. "/empty:\n", "the header alone")
t.eq(names(), "", "no entries")
t.eq(t.echo(), nil, "no error")
keys "* /"
keys "t"
keys "s"
t.expect_echo "Sorted by date"
keys "s"
t.eq(text(), "  " .. dir .. "/empty:\n", "still the header alone")
keys "^"
t.eq(at(), "empty", "^ goes up, point on empty")

set_dots(true)
expect_listing(true)
t.eq(names(), ". .. empty sub a.txt b.md", "with . and ..")
keys "* /"
t.eq(marked(), "empty sub", "* / passes . and .. over")
keys "t"
t.eq(marked(), "a.txt b.md", "so does t")
keys "U"
t.eq(marked(), "", "U")
goto_entry "a.txt"
keys "s"
t.eq(names(), ". .. b.md sub a.txt empty", "by date, . and .. the newest")
t.eq(at(), "b.md", "point on the newest entry other than . and ..")
keys "s"
goto_entry "sub"
keys "i"
t.eq(names(), ". .. inner.txt", "sub's entries with . and ..")
t.eq(at(), "inner.txt", "point on the first file after . and ..")
keys "^"
t.eq(at(), "sub", "^ goes up, point on sub")
goto_entry "empty"
keys "i"
t.eq(names(), ". ..", "an empty directory lists . and ..")
keys "^"
t.eq(at(), "empty", "^ goes up, point on empty")

local function panes()
  return t.lua [[
    local listing = ned.window.current().buffer.name
    local out = {}
    for _, v in ipairs(ned.window.list()) do
      local b = v.buffer
      if b.name ~= listing then out[#out + 1] = b:text(0, b:len()) end
    end
    return table.concat(out, "\n")
  ]]
end

local function dots_in_panes()
  return ("\n" .. panes()):find("\n%.%.?/") ~= nil
end

local function windows()
  return t.lua [[ return #ned.window.list() ]]
end

set_dots(false)
goto_entry "sub"
keys "r"
t.eq(windows(), 3, "three panes")
t.eq(names(), "empty sub a.txt b.md", "the layout's listing without . and ..")
t.ok(not dots_in_panes(), "no . or .. in the panes: " .. panes())
set_dots(true)
t.eq(names(), ". .. empty sub a.txt b.md", "the layout's listing with . and ..")
t.ok(not dots_in_panes(), "still none in the panes: " .. panes())
keys "r"
t.eq(windows(), 1, "the listing alone again")

keys "M-a"
goto_entry ".."
keys "x"
t.lua [[
  local b = ned.window.current().buffer
  local at = b:text(0, b:len()):find(" a.txt\n", 1, true)
  b:replace(at, at + #"a.txt", "c.txt")
]]
keys "C-c C-c"
t.expect_echo "Applied 1 edits"
t.eq(t.proc.run("cat", dir .. "/c.txt").stdout, "a\n", "a.txt is renamed to c.txt")
t.eq(t.proc.run("ls", "-A", dir).stdout, "b.md\nc.txt\nempty\nsub\n", "nothing else is renamed")
t.eq(names(), ". .. empty sub b.md c.txt", "the listing with . and .. again")
expect_listing(true)
