-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- The project tree inherits Dired bindings while keeping its own navigation and focus rules.

local t = ned.test
t.area_keys()

local readme = t.file("proj/README.md", "# proj\n")
local dir = readme:match("^(.*)/README%.md$")
local main_rs = t.file("proj/src/main.rs", "fn main() {}\n")
local inner = t.file("proj/src/deep/inner.rs", "// inner\n")
t.file("proj/docs/guide.md", "guide\n")
t.lua [[ ned.opt.project.root_markers = {} ]]

local function run(command)
  t.lua(([[ ned.spawn(function() ned.command.run(%q) end) ]]):format(command))
  t.settle()
end
local function current()
  return t.lua [[ return ned.window.current().buffer.name ]]
end
local function tree()
  return t.lua [[ local v = ned.window.side("left") return v and v.buffer.name ]]
end
local function listed()
  return t.lua [[
    local b = ned.window.side("left").buffer
    local paths = {}
    for _, e in ipairs(ned.dir.entries(b, 1, b:line_count())) do paths[#paths + 1] = e.path end
    return table.concat(paths, "|")
  ]]
end
local function at_point()
  return t.lua [[
    local v = ned.window.side("left")
    local e = ned.dir.entry_at(v.buffer, v:selections()[1].head)
    return e and e.path
  ]]
end
local function goto_entry(path)
  t.lua(([[
    local v = ned.window.side("left")
    for _, e in ipairs(ned.dir.entries(v.buffer, 1, v.buffer:line_count())) do
      if e.path == %q then v:set_selections({ e.start + e.cols.name[1] }) return end
    end
    error("no entry of %s")
  ]]):format(path, path))
end

t.open(readme)
run "dir.side"
local name = tree()
t.eq(current(), name, "the tree is selected")

goto_entry(dir .. "/src")
t.keys "RET"
t.settle()
t.ok(listed():find(main_rs, 1, true), "RET expanded src: " .. listed())
t.eq(current(), name, "still in the tree")
t.eq(at_point(), dir .. "/src", "point stays on src")
t.keys "RET"
t.settle()
t.ok(not listed():find(main_rs, 1, true), "RET folded src: " .. listed())
t.keys "TAB"
t.settle()
t.ok(listed():find(main_rs, 1, true), "TAB expanded it too")

goto_entry(main_rs)
t.keys "m"
t.settle()
t.eq(t.lua(([[ return ned.dir.marked(ned.buffer.get(%q))[1] ]]):format(name)), main_rs, "m marks in the tree")
t.keys "u"
t.settle()

goto_entry(main_rs)
t.keys "TAB"
t.settle()
t.ok(t.lua [[
  for _, v in ipairs(ned.window.list()) do if v.buffer.name == "main.rs" then return true end end
  return false
]], "main.rs shows in the main window")
t.eq(current(), name, "the tree keeps the focus")
t.eq(tree(), name, "and its window")

goto_entry(dir .. "/src")
t.keys "RET"
t.settle()
t.ok(not listed():find(main_rs, 1, true), "src folded: " .. listed())
goto_entry(readme)
t.keys "RET"
t.settle()
t.eq(current(), "README.md", "RET opened README.md, focused")
t.eq(tree(), name, "the tree kept its window")

t.lua(([[ ned.spawn(function() ned.command.run("file.find", { %q }) end) ]]):format(inner))
t.settle()
t.eq(current(), "inner.rs", "the main window shows inner.rs")
t.ok(listed():find(inner, 1, true), "src and src/deep expanded at once: " .. listed())
t.eq(at_point(), inner, "the tree's point on it")

run "dir.side_focus"
goto_entry(dir .. "/docs")
t.keys "f"
t.settle()
t.ok(listed():find(dir .. "/docs/guide.md", 1, true), "f opened docs in place: " .. listed())
t.ok(listed():find(readme, 1, true), "the root is still proj")
t.eq(current(), name, "still in the tree")

t.keys "^"
t.settle()
t.ok(tree():find("^tree: "), "the tree keeps its window: " .. tostring(tree()))
t.ok(listed():find(readme, 1, true) and listed():find(dir .. "/docs/guide.md", 1, true), "proj open: " .. listed())
t.eq(at_point(), dir, "point on proj")

run "dir.side_root"
t.type "proj/src"
t.keys "RET"
t.settle()
t.ok(listed():find(main_rs, 1, true) and not listed():find(readme, 1, true), "the root is src: " .. listed())
t.ok(tree():find("src/$"), "the tree named after it: " .. tree())
t.eq(current(), tree(), "the tree keeps the focus")
t.keys "^"
t.settle()
t.ok(listed():find(readme, 1, true) and listed():find(main_rs, 1, true), "proj again, src open: " .. listed())
t.ok(listed():find(dir .. "/docs/guide.md", 1, true), "docs, left out by the root picked, open again: " .. listed())


t.lua [[ ned.keymap.set("dir", "TAB", ned.cmd.dir.details_toggle) ]]
local before, text = listed(), t.buffer(tree())
t.keys "TAB"
t.settle()
t.eq(listed(), before, "TAB no longer expands")
t.ok(#t.buffer(tree()) > #text, "it shows the details instead:\n" .. t.buffer(tree()))
