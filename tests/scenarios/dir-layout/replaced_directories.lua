-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Directory decorations disappear when files replace the listed directories.

local t = ned.test
t.area_keys()
t.lua [[ ned.opt.dir.collapse = true ]]
local dir = t.file("tree/chain/child/leaf", ""):match("^(.*)[/\\]chain[/\\]child[/\\]leaf$")
t.mkdir(dir .. "/empty")
t.lua(([[ ned.dir.open(%q) ]]):format(dir))
t.settle()

local function decorations()
  return t.lua [[
    local found = {}
    for _, d in ipairs(ned.decor.namespace("dirvish-collapse"):get(ned.buffer.current())) do
      found[#found + 1] = d.text or d.face
    end
    return table.concat(found, ",")
  ]]
end

t.eq(decorations(), "|child|leaf,dir-collapse-empty-dir")
for _, name in ipairs { "chain", "empty" } do
  assert(os.rename(dir .. "/" .. name, dir .. "/../old-" .. name))
  t.file("tree/" .. name, "replacement")
end
-- A refresh can discover both new files before any watch on the old directories fires.
t.keys "g"
t.settle()
t.eq(decorations(), "", "the replacement files have neither a directory chain nor an empty face")
