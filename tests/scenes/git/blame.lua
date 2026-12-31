-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- size: 120x30
-- ext: git

-- Blame bars show commit age, with details at point and under the pointer.

local t = ned.test
t.scheme "ned-adv360"
local dir = t.git.fixture("demo")
t.open(dir .. "/src/lib.rs")
t.git.wait(20000)
t.keys "C-x 1"
t.keys "SPC m f"
t.keys "b"
for _ = 1, 100 do
  t.git.wait(200)
  t.settle()
  if (t.echo() or ""):find("Blame", 1, true) == nil and t.lua [[ return ned.buffer.current().read_only ]] then
    break
  end
end
local named = nil
for _ = 1, 100 do
  t.git.wait(200)
  t.pointer { buffer = "lib.rs", row = 3, col = 1 }
  t.settle()
  named = t.screen():find("{}    Research Bot  ", 1, true)
  if named then
    break
  end
end
t.ok(named, t.screen())
t.keys "C-n"
t.settle()
t.ok(t.screen():find('"hi");    Research Bot  ', 1, true), t.screen())
