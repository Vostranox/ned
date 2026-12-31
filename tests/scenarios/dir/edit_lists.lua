-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Name edits can rename search results and expanded subtrees and change link targets.

local t = ned.test
t.area_keys()

local function text()
  return t.lua [[ local b = ned.view.current().buffer return b:text(0, b:len()) ]]
end

local function read(path)
  local r = t.proc.run("cat", path)
  return r.code == 0 and r.stdout or nil
end

local function rename_fields(renames)
  t.lua(([[
    local renames = %s
    local b = ned.view.current().buffer
    local text = b:text(0, b:len())
    local edits = {}
    for name, new in pairs(renames) do
      local at = text:find(" " .. name .. "\n", 1, true)
      assert(at, "no field " .. name)
      edits[#edits + 1] = { at, at + #name, new }
    end
    table.sort(edits, function(x, y) return x[1] > y[1] end)
    for _, e in ipairs(edits) do
      b:replace(e[1], e[2], e[3])
    end
  ]]):format(renames))
end

local root = t.file("fdw/src/main.rs", "fn main() {}\n"):match("^(.*)/src/main%.rs$")
t.file("fdw/sub/x", "X\n")

t.lua(([[ ned.dir.open(%q) ]]):format(root))
t.settle()
t.keys "."
t.keys "RET"
t.type "main"
t.keys "RET"
t.settle()
t.eq(t.lua "return ned.view.current().buffer.name", "Fd: main", "the fd listing")
t.ok(text():find(" src/main%.rs\n"), "its name is the relative path: " .. text())
t.keys "M-a"
rename_fields [[{ ["src/main.rs"] = "src/app.rs" }]]
t.keys "C-c C-c"
t.settle()
t.eq(read(root .. "/src/app.rs"), "fn main() {}\n", "renamed inside src")
t.eq(read(root .. "/src/main.rs"), nil, "the old name is gone")
t.eq(t.proc.run("test", "-e", root .. "/src/src").code, 1, "no src/src was made")

t.lua(([[ ned.dir.open(%q) ]]):format(root))
t.settle()
local s = text()
local at = s:find(" sub\n", 1, true)
t.lua(("ned.view.current():set_selections({ %d })"):format(at))
t.keys "TAB"
t.settle()
t.ok(text():find("│[^\n]* x\n"), "sub is expanded: " .. text())
t.keys "M-a"
rename_fields [[{ sub = "sub2", x = "y" }]]
t.keys "C-c C-c"
t.settle()
t.eq(read(root .. "/sub2/y"), "X\n", "x renamed inside the renamed directory")
t.eq(t.proc.run("test", "-e", root .. "/sub").code, 1, "no sub is left behind")

local null = t.lua [[ return ned.os ]] == "windows" and "NUL" or "/dev/null"
t.symlink("src/app.rs", root .. "/link")
t.keys "g"
t.settle()
t.keys "M-a"
t.lua [[
  local b = ned.view.current().buffer
  local text = b:text(0, b:len())
  -- A Windows listing shows the target as Windows writes it, `src\app.rs`.
  local at = text:find(" link %-> src[/\\]app%.rs\n") - 1 + #" link -> "
  b:replace(at, at + #"src/app.rs", "")
]]
t.keys "C-c C-c"
t.settle()
t.eq(t.readlink(root .. "/link"), null, "the link points at the null device")
t.ok(not text():find("wdired", 1, true), "no temporary link is left: " .. text())
