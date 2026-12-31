-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Recent files follow visits and respect the current space's buffer filter.

local t = ned.test
t.area_keys()
local check, abbreviated = dofile(t.root() .. "/tests/scenarios/switchers/support/layouts.lua")
t.lua [[ ned.opt.recent_files.exclude = {} ]]
local files = {}
for _, name in ipairs { "mru-a", "mru-b", "mru-c" } do
  files[name] = t.file(name, name .. "\n")
  t.open(files[name])
end

check("file.recent", function()
  for _, name in ipairs { "mru-b", "mru-a", "mru-c" } do
    t.lua(("ned.window.current():set_buffer(ned.buffer.get(%q))"):format(name))
    t.settle()
  end
  return abbreviated(files["mru-a"])
end, function()
  t.eq(t.lua("return ned.buffer.current().path"), files["mru-a"])
end)

t.lua [[ ned.opt.space.buffers = "own"; ned.space.switch("work") ]]
local work = t.file("work.txt", "work\n")
t.open(work)
t.keys "M-x file.recent RET"
t.settle()
t.eq(t.lua("return ned.picker.session().current"), abbreviated(work))
t.keys "RET"
t.settle()
t.eq(t.lua("return ned.buffer.current().name"), "work.txt")
