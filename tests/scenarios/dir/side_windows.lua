-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- On Windows the tree follows paths across changes of case and directory separator.

local t = ned.test
t.area_keys()
if t.lua [[ return ned.os ]] ~= "windows" then
  print("dir/side_windows: Windows paths only")
  return
end

local readme = t.file("Proj/README.md", "# proj\n")
local dir = readme:match("^(.*)/README%.md$")
local inner = t.file("Proj/Src/Deep/inner.rs", "// inner\n")
t.lua [[ ned.opt.project.root_markers = {} ]]

local function run(command)
  t.lua(([[ ned.spawn(function() ned.command.run(%q) end) ]]):format(command))
  t.settle()
end
local function tree()
  return t.lua [[ local v = ned.window.side("left") return v and v.buffer.name ]]
end
local function listed()
  return t.lua [[
    local b = ned.window.side("left").buffer
    local paths = {}
    for _, e in ipairs(ned.dir.entries(b, 1, b:line_count())) do paths[#paths + 1] = e.path:lower() end
    return table.concat(paths, "|")
  ]]
end
local function at_point()
  return t.lua [[
    local v = ned.window.side("left")
    local e = ned.dir.entry_at(v.buffer, v:selections()[1].head)
    return e and e.path:lower()
  ]]
end

t.open(readme)
run "dir.side"
t.ok(tree(), "a tree")

local typed = (dir .. "/Src"):lower():gsub("/", "\\")
run "dir.side_root"
t.type(typed)
t.keys "RET"
t.settle()
t.ok(not listed():find(readme:lower(), 1, true), "the root is src: " .. listed())

run "dir.side_focus"
t.lua(([[ ned.spawn(function() ned.command.run("file.find", { %q }) end) ]]):format(inner))
t.settle()
t.eq(t.lua [[ return ned.window.current().buffer.name ]], "inner.rs", "inner.rs in the main window")
t.ok(listed():find(inner:lower(), 1, true), "Deep expanded: " .. listed())
t.eq(at_point(), inner:lower(), "the tree's point on it")

run "dir.side_focus"
t.keys "^"
t.settle()
t.ok(listed():find(readme:lower(), 1, true) and listed():find(inner:lower(), 1, true), "src and Deep open: " .. listed())
t.eq(at_point(), (dir .. "/Src"):lower(), "point on src")
