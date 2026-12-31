-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Text and source files get a final newline on save. Unknown file types keep their original ending.

local t = ned.test
t.area_keys()

for _, case in ipairs({ { "d.qqq", "abc", "a file of no known type adds none" },
                        { "e.txt", "abc\n", "text mode adds one" },
                        { "f.c", "abc\n", "a programming mode adds one" } }) do
  local name, want, why = case[1], case[2], case[3]
  local path = t.file(name, "ab")
  t.open(name)
  t.lua [[ local b = ned.buffer.current(); b:insert(b:len(), "c") ]]
  t.keys "C-x C-s"
  t.settle()
  local f = io.open(path, "rb")
  local disk = f:read("a")
  f:close()
  t.eq(disk, want, why)
end
