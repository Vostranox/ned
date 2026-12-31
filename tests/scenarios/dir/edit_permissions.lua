-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Permission bits can be overwritten or toggled individually during a name edit.

local t = ned.test
t.area_keys()

local file = t.file("perm/p", "P\n")
local dir = file:match("^(.*)/p$")
t.proc.run("chmod", "644", file)

local function line_of_p()
  return t.lua [[
    local b = ned.view.current().buffer
    local text = b:text(0, b:len())
    local stop = text:find(" p\n", 1, true)
    local start = stop
    while start > 1 and text:sub(start - 1, start - 1) ~= "\n" do start = start - 1 end
    return text:sub(start, stop + 1)
  ]]
end

t.lua(([[ ned.dir.open(%q) ]]):format(dir))
t.settle()
t.keys "M-a"
t.settle()
t.expect_echo "Editing the list: C-c C-c commits, C-c C-k aborts"
-- The mark, space and type precede the first permission bit.
t.lua [[
  local b = ned.view.current().buffer
  local text = b:text(0, b:len())
  local stop = text:find(" p\n", 1, true)
  local start = stop
  while start > 1 and text:sub(start - 1, start - 1) ~= "\n" do start = start - 1 end
  ned.view.current():set_selections({ start - 1 + 3 })
]]
local before = line_of_p()
-- Windows shows file attributes in place of permission bits.
if t.lua [[ return ned.os ]] == "windows" then
  for _, key in ipairs { "SPC", "x", "r" } do
    t.keys(key)
    t.settle()
    t.expect_echo "Text is read-only"
  end
  t.eq(line_of_p(), before, "the attributes are left as they are")
  t.keys "C-c C-c"
  t.settle()
  t.eq(t.stat(file).kind, "file", "p is still there")
  return
end
t.ok(before:find("^  %.rw%-r%-%-r%-%-"), "the listing shows rw-r--r--: " .. before)
t.keys "SPC"
t.keys "q"
t.keys "x"
t.settle()
local after = line_of_p()
t.eq(#after, #before, "the line keeps its length")
t.ok(after:find("^  %.%-wxr%-%-r%-%-"), "SPC toggled r, q moved on, x set the bit: " .. after)
t.keys "C-c C-c"
t.settle()
t.eq(t.stat(file).mode, "344", "the mode the bits say")

for _, answer in ipairs { "n", "C-g" } do
  local src = t.file("pair" .. answer .. "/a", "A")
  t.file("pair" .. answer .. "/b", "B")
  t.proc.run("chmod", "600", src)
  t.lua(([[ ned.dir.open(%q) ]]):format(src:match("^(.*)/a$")))
  t.settle()
  t.keys "C-x C-q"
  t.lua [[
    local view = ned.view.current()
    local b = view.buffer
    local text = b:text(0, b:len())
    local at = text:find(" a\n", 1, true)
    b:replace(at, at + 1, "b")
    view:set_selections({ #text:sub(1, at):match(".*\n") + 3 })
  ]]
  t.keys "r w - r - - r - - C-c C-c"
  t.settle()
  t.ok(t.buffer("Minibuf-1"):find("overwrite"), "the name is taken")
  t.eq(t.stat(src).mode, "600", "no mode change before confirmation")
  t.keys(answer)
  t.settle()
  t.eq(t.stat(src).mode, "600", "the refused row keeps its mode")
end
